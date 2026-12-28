//! Channel core with a fake in-memory driver: status, allowFrom and pairing,
//! channel commands, and the relay (answers, tool hints, progress,
//! streaming, stored reply targets).

use punibot_core::channels::{
    self, async_trait, Channel, ChannelContext, ChannelFactory, ChannelState, Inbound, Login, LoginStep, OutKind, Outbound, SendError, Stop, Target,
};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Msg(OutKind, String, Value),
    Stream(String, bool),
    Started,
    Finished,
}

struct Fake {
    ctx: ChannelContext,
    log: Arc<Mutex<Vec<Sent>>>,
    streaming: bool,
}

#[async_trait]
impl Channel for Fake {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        if self.ctx.str("token") == "bad" {
            return Err("token rejected".into());
        }
        if self.ctx.str("token") == "offline" {
            self.ctx.set_reconnecting("no network");
        } else {
            self.ctx.set_connected(Some("fake bot".into()));
        }
        stop.wait().await;
        Ok(())
    }
    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        if ["cut off", "offline"].contains(&self.ctx.str("token").as_str()) {
            return Err(SendError::fatal("cannot be reached"));
        }
        self.log.lock().unwrap().push(Sent::Msg(msg.kind, msg.text.clone(), msg.target.meta.clone()));
        Ok(())
    }
    fn streaming(&self) -> bool {
        self.streaming
    }
    fn stream_interval(&self) -> Duration {
        Duration::from_millis(10)
    }
    async fn stream_update(&self, _t: &Target, _sid: &str, text: &str, done: bool) -> Result<(), SendError> {
        self.log.lock().unwrap().push(Sent::Stream(text.to_string(), done));
        Ok(())
    }
    async fn turn_started(&self, _t: &Target) {
        self.log.lock().unwrap().push(Sent::Started);
    }
    async fn turn_finished(&self, _t: &Target) {
        self.log.lock().unwrap().push(Sent::Finished);
    }
}

type Made = Arc<Mutex<Vec<Arc<Fake>>>>;

struct FakeFactory(&'static str, Made);

#[async_trait]
impl ChannelFactory for FakeFactory {
    fn name(&self) -> &'static str {
        self.0
    }
    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let streaming = ctx.bool("streaming", false);
        let ch = Arc::new(Fake { ctx, log: Arc::default(), streaming });
        self.1.lock().unwrap().push(ch.clone());
        Ok(ch)
    }
    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        if ctx.str("token") == "bad" { Err("token rejected".into()) } else { Ok("fake bot".into()) }
    }
    fn supports_login(&self) -> bool {
        true
    }
    /// Shows a QR code, asks for a code, and returns a token built from it.
    async fn login(&self, _ctx: &ChannelContext, login: Login) -> Result<serde_json::Map<String, Value>, String> {
        login.show(LoginStep::Qr { data: "fake://qr".into(), hint: "Scan".into() });
        if !login.sleep(Duration::from_millis(50)).await {
            return Err("cancelled".into());
        }
        let code = login.ask("Code?", Duration::from_secs(5)).await.ok_or("no code")?;
        let mut out = serde_json::Map::new();
        out.insert("token".into(), json!(format!("tok-{code}")));
        out.insert("dm.enabled".into(), json!(true));
        Ok(out)
    }
}

/// A fake OpenAI server: the first request of each turn calls `list_dir`
/// when the user text contains "tool" and searches the web when it contains
/// "shop", then answers "done".
async fn fake_llm() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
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
                let req: Value = serde_json::from_slice(&buf[start..start + len]).unwrap_or(Value::Null);
                let msgs = req["messages"].as_array().cloned().unwrap_or_default();
                let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("").to_string();
                let last_user = msgs.iter().rev().find(|m| m["role"] == "user").map(|m| m["content"].to_string()).unwrap_or_default();
                let chunks = if last_role == "user" && last_user.contains("tool") {
                    vec![
                        json!({"choices": [{"delta": {"content": "Looking."}}]}),
                        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "list_dir", "arguments": "{\"path\": \".\"}"}}]}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    ]
                } else if last_role == "user" && last_user.contains("shop") {
                    vec![
                        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "s1", "function": {"name": "web_search", "arguments": "{\"query\": \"áo thun cotton\"}"}}]}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    ]
                } else {
                    vec![
                        json!({"choices": [{"delta": {"content": "do"}}]}),
                        json!({"choices": [{"delta": {"content": "ne"}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                    ]
                };
                let mut body = String::new();
                for c in chunks {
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

/// Who is approved stands in one file of the data folder: tests that change it
/// take turns.
static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn setup(name: &'static str, section: Value) -> (Arc<AppState>, Made) {
    // The tests run side by side in one program: they share its data folder, so
    // that none of them loses it when the next one begins.
    static HOME: std::sync::Once = std::sync::Once::new();
    HOME.call_once(|| std::env::set_var("PUNIBOT_HOME", std::env::temp_dir().join(format!("punibot-ch-home-{}", uuid::Uuid::new_v4().simple()))));
    let root = std::env::temp_dir().join(format!("punibot-ch-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(fake_llm().await), api_key: Some("k".into()), ..Default::default() });
    cfg.channels.insert(name.into(), section);
    let db = DbStore::open(&root.join("s.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    let made: Made = Arc::default();
    channels::register_driver(Arc::new(FakeFactory(name, made.clone())));
    state.channels.sync_channel(&state, &cfg, name).await;
    (state, made)
}

async fn wait_for(log: &Arc<Mutex<Vec<Sent>>>, pred: impl Fn(&[Sent]) -> bool) -> Vec<Sent> {
    for _ in 0..200 {
        let l = log.lock().unwrap().clone();
        if pred(&l) {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out; log: {:?}", log.lock().unwrap());
}

fn dm(text: &str, sender: &str) -> Inbound {
    Inbound { sender_id: sender.into(), chat_id: format!("chat-{sender}"), text: text.into(), is_dm: true, meta: json!({ "reply_to": 7 }), ..Default::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_pairing_and_answers() {
    // Command replies follow the app's language; these tests check the English ones.
    punibot_core::island::set_lang("en");
    let _turn = PAIRING.lock().await;
    let (state, made) = setup("fake1", json!({ "enabled": true, "token": "ok", "allowFrom": ["alice"] })).await;
    let ch = made.lock().unwrap()[0].clone();
    for _ in 0..50 {
        if state.channels.status("fake1").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let st = state.channels.status("fake1").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("fake bot")));

    // Unknown sender in a DM: pairing code, no turn. In a group: silence.
    assert!(!ch.ctx.receive(ch.clone(), dm("hi", "mallory")).await);
    let log = wait_for(&ch.log, |l| !l.is_empty()).await;
    assert!(matches!(&log[0], Sent::Msg(OutKind::Pairing, t, _) if t.contains("pairing code")), "{log:?}");
    let mut group = dm("hi", "eve");
    group.is_dm = false;
    assert!(!ch.ctx.receive(ch.clone(), group).await);

    // Allowed sender: tool hint, progress text, then the answer, all to the
    // reply target with its meta.
    ch.log.lock().unwrap().clear();
    assert!(ch.ctx.receive(ch.clone(), dm("please use a tool", "alice")).await);
    let log = wait_for(&ch.log, |l| l.contains(&Sent::Finished)).await;
    let msgs: Vec<(OutKind, String)> = log.iter().filter_map(|s| if let Sent::Msg(k, t, _) = s { Some((*k, t.clone())) } else { None }).collect();
    assert_eq!(msgs.first().map(|m| m.0), Some(OutKind::Progress), "{log:?}");
    assert!(msgs.iter().any(|(k, t)| *k == OutKind::ToolHint && t.contains("list_dir")), "{log:?}");
    assert_eq!(msgs.last(), Some(&(OutKind::Answer, "done".to_string())));
    assert_eq!(log.first(), Some(&Sent::Started));
    assert!(log.iter().all(|s| !matches!(s, Sent::Msg(_, _, m) if m["reply_to"] != 7)));

    // Commands are answered without a turn.
    ch.log.lock().unwrap().clear();
    assert!(ch.ctx.receive(ch.clone(), dm("/stop", "alice")).await);
    let log = wait_for(&ch.log, |l| !l.is_empty()).await;
    assert_eq!(log[0], Sent::Msg(OutKind::Command, "Nothing is running.".into(), json!({ "reply_to": 7 })));

    // The message tool path keeps the stored target.
    let target = channels::stored_target(&state, "fake1:chat-alice").unwrap();
    assert_eq!(target.meta["reply_to"], 7);
    ch.log.lock().unwrap().clear();
    channels::send_outbound(&state, "fake1", "chat-alice", "ping", &[], &[]).await.unwrap();
    assert_eq!(ch.log.lock().unwrap()[0], Sent::Msg(OutKind::Answer, "ping".into(), json!({ "reply_to": 7 })));
}

/// "Khi khách hỏi giá: không tra mạng": what the customer writes says what the
/// talk is about, whatever the model looks for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_customers_question_brings_up_the_rule_for_it() {
    use punibot_core::rules::{parse, Settings};
    punibot_core::island::set_lang("en");
    let (state, made) = setup("fake9", json!({ "enabled": true, "token": "ok", "allowFrom": ["alice"] })).await;
    let ch = made.lock().unwrap()[0].clone();
    let mut cfg = state.config.read().await.clone();
    Settings { rules: parse("## Khi khách hỏi giá\n- Không tra mạng.", ""), ..Default::default() }.write(&mut cfg);
    *state.config.write().await = cfg;
    // With the word, without accents, and one that goes on with both.
    for (n, said) in ["Giá áo thun bao nhiêu vậy shop?", "gia ao khoac bao nhieu shop", "còn áo len thì sao shop?"].into_iter().enumerate() {
        ch.log.lock().unwrap().clear();
        assert!(ch.ctx.receive(ch.clone(), dm(said, "alice")).await);
        wait_for(&ch.log, |l| l.contains(&Sent::Finished)).await;
        let stored = state.db.lock().unwrap().get_messages("fake9:chat-alice").unwrap();
        let results: Vec<&str> = stored.iter().filter(|m| m.role == "tool").map(|m| m.content.as_str()).collect();
        assert!(results.len() == n + 1 && results[n].starts_with("Not run: this breaks the owner's Rule 1: Khi khách hỏi giá"), "{said}: {results:?}");
    }
}

/// What PUNI answers to a command.
async fn reply_to(ch: &Arc<Fake>, ctx: &ChannelContext, msg: Inbound) -> String {
    ch.log.lock().unwrap().clear();
    assert!(ctx.receive(ch.clone(), msg).await);
    let log = ch.log.lock().unwrap().clone();
    match log.as_slice() {
        [Sent::Msg(OutKind::Command, text, _)] => text.clone(),
        other => panic!("not one answer to a command: {other:?}"),
    }
}

/// The code that waits for the owner's decision on this sender.
fn code_for(channel: &str, sender: &str) -> Option<String> {
    let waiting = punibot_core::pairing::list_payload();
    let own = waiting["requests"].as_array().unwrap().iter().find(|r| r["channel"] == channel && r["sender_id"] == sender)?;
    own["code"].as_str().map(str::to_string)
}

/// Whoever is approved may ask PUNI about everything, so approving is for the
/// owner: in the app, or in the private chat of somebody he let in as a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_or_everybody_cannot_approve_codes() {
    use punibot_core::pairing::{approve_code, is_approved};
    punibot_core::island::set_lang("en");
    let _turn = PAIRING.lock().await;
    // "-100" is a group that was let in as a whole.
    let (_state, made) = setup("fake8", json!({ "enabled": true, "token": "ok", "allowFrom": ["alice", "-100"] })).await;
    let ch = made.lock().unwrap()[0].clone();
    let in_group = |text: &str, sender: &str| Inbound { chat_id: "-100".into(), is_dm: false, authorization_id: Some("-100".into()), ..dm(text, sender) };

    // Mallory of that group writes in private: a code, but not how it is approved.
    assert!(!ch.ctx.receive(ch.clone(), dm("hi", "mallory")).await);
    let log = wait_for(&ch.log, |l| !l.is_empty()).await;
    assert!(matches!(&log[0], Sent::Msg(OutKind::Pairing, t, _) if t.contains("pairing code") && t.contains("PUNI app") && !t.contains("/pairing") && !t.contains("approve ")), "{log:?}");
    let code = code_for("fake8", "mallory").unwrap();
    approve_code(&punibot_core::pairing::generate_or_get_code("fake8", "dave")).unwrap();

    // In the group nobody decides on it, and nobody learns who else is in.
    let first = reply_to(&ch, &ch.ctx, in_group("/pairing", "mallory")).await;
    let (approve, deny) = (format!("/pairing approve {code}"), format!("/PAIRING@bot deny {code}"));
    for (text, sender) in [("/pairing list", "mallory"), (approve.as_str(), "mallory"), (approve.as_str(), "alice"), (deny.as_str(), "eve"), ("/pairing revoke fake8 dave", "eve")] {
        let r = reply_to(&ch, &ch.ctx, in_group(text, sender)).await;
        assert_eq!(r, first, "{text} by {sender}");
    }
    assert!([code.as_str(), "mallory", "dave", "alice", "fake8", "/pairing"].iter().all(|w| !first.contains(*w)), "{first}");
    assert!(code_for("fake8", "mallory").is_some() && !is_approved("fake8", "mallory") && is_approved("fake8", "dave"));
    assert!(!reply_to(&ch, &ch.ctx, in_group("/help", "alice")).await.contains("pairing"));

    // Nor somebody who is let in because everybody is, in private or not.
    let mut open = ch.ctx.clone();
    open.section.insert("allowFrom".into(), json!(["*"]));
    for msg in [dm(&approve, "bob"), Inbound { authorized: Some(true), authorization_id: Some("*".into()), ..dm(&approve, "bob") }, in_group("/pairing list", "bob")] {
        assert_eq!(reply_to(&ch, &open, msg).await, first);
    }
    assert!(!reply_to(&ch, &open, dm("/help", "bob")).await.contains("pairing"));
    assert!(!is_approved("fake8", "mallory"));

    // The private chat of a person the owner named: as in the app.
    assert!(reply_to(&ch, &ch.ctx, dm("/help", "alice")).await.contains("/pairing"));
    let list = reply_to(&ch, &ch.ctx, dm("/pairing", "alice")).await;
    assert!(list.contains(&code) && list.contains("fake8:mallory") && list.contains("fake8:dave"), "{list}");
    assert!(reply_to(&ch, &ch.ctx, dm(&approve, "alice")).await.contains("approved"));
    assert!(is_approved("fake8", "mallory") && code_for("fake8", "mallory").is_none());

    // Approved by pairing is let in as a person, too. But nobody lets himself in.
    let own = punibot_core::pairing::generate_or_get_code("fake8", "mallory");
    let r = reply_to(&ch, &ch.ctx, dm(&format!("/pairing approve {}", own.to_lowercase()), "mallory")).await;
    assert!(r.contains("your own code") && code_for("fake8", "mallory") == Some(own), "{r}");
    let other = punibot_core::pairing::generate_or_get_code("fake8", "erin");
    assert!(reply_to(&ch, &ch.ctx, dm(&format!("/pairing approve {other}"), "mallory")).await.contains("approved"));
    assert!(is_approved("fake8", "erin"));

    // An entry of his own that is not his id: the driver has found it.
    open.section.insert("allowFrom".into(), json!(["*", "@carol"]));
    let carol = |entry: Option<&str>| Inbound { authorized: Some(true), authorization_id: entry.map(str::to_string), ..dm("/pairing list", "77") };
    assert!(reply_to(&ch, &open, carol(Some("@carol"))).await.contains("fake8:erin"));
    assert_eq!(reply_to(&ch, &open, carol(None)).await, first);
}

/// A Linear session looks like a direct chat to its driver, but it stands under
/// an issue the whole team reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_others_read_along_in_is_no_place_for_pairing() {
    punibot_core::island::set_lang("en");
    let (_state, made) = setup("linear", json!({ "enabled": true, "token": "ok", "allowFrom": ["alice"] })).await;
    let ch = made.lock().unwrap()[0].clone();
    let r = reply_to(&ch, &ch.ctx, dm("/pairing list", "alice")).await;
    assert!(r.contains("PUNI app") && !r.contains("Pending"), "{r}");
}

/// A reminder for a chat on a channel that cannot be reached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reminder_for_a_channel_is_not_lost_without_a_word() {
    use punibot_core::cron_jobs::{add_job, load_jobs, run_due, CronScheduleSpec};
    punibot_core::island::set_lang("en");
    for (name, token, expected) in [("fake5", "cut off", "done"), ("fake6", "offline", "fake6 is not connected")] {
        let (state, _made) = setup(name, json!({ "enabled": true, "token": token })).await;
        let state_now = if token == "offline" { ChannelState::Starting } else { ChannelState::Running };
        for _ in 0..100 {
            let s = state.channels.status(name).await;
            if s.state == state_now && (s.error.is_some() || s.detail.is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let cfg = state.config.read().await.clone();
        let mut bus = state.subscribe();
        let now = chrono::Utc::now().timestamp_millis();
        let key = format!("{name}:chat-alice");
        state.db.lock().unwrap().ensure_session(&key, None, None).unwrap();
        add_job(&cfg, "Trà".into(), "uống trà".into(), CronScheduleSpec { kind: "at".into(), at_ms: Some(now + 60_000), ..Default::default() }, Some(key.clone()), true).unwrap();
        let mut tries = 0;
        let text = loop {
            for h in run_due(&state, now + 60_000 + tries * 15 * 60_000).await {
                h.await.unwrap();
            }
            tries += 1;
            let shown = tokio::time::timeout(Duration::from_millis(1_500), async {
                loop {
                    if let Ok(ev) = bus.recv().await {
                        if ev.payload["event"] == "notification" {
                            return ev.payload["text"].as_str().unwrap().to_string();
                        }
                    }
                }
            });
            match shown.await {
                Ok(text) => break text,
                Err(_) => assert!(token == "offline" && tries < 5, "nobody hears of it"),
            }
        };
        assert!(text.contains(expected) && text.contains(name), "{text}");
        let stored = state.db.lock().unwrap().get_messages(&key).unwrap();
        if token == "offline" {
            // The model was not asked for an answer nobody gets, and PUNI goes on trying.
            let job = load_jobs(&cfg).remove(0);
            assert!(tries == 4 && job.enabled && job.retries == 4 && stored.iter().all(|m| m.role == "assistant" && m.content.contains("Trà")), "{job:?}");
        } else {
            assert!(load_jobs(&cfg).is_empty() && stored.last().unwrap().content == "done");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_is_known_as_one_and_a_thread_gets_its_messages() {
    punibot_core::island::set_lang("en");
    let (state, made) = setup("fake7", json!({ "enabled": true, "token": "ok", "allowFrom": ["*"] })).await;
    let ch = made.lock().unwrap()[0].clone();
    let group = |thread: &str| Inbound { sender_id: "eve".into(), chat_id: "g1".into(), text: "/stop".into(), session_key: Some(format!("fake7:g1{thread}")), meta: json!({ "thread": thread }), ..Default::default() };
    for msg in [group(""), group(":t2"), dm("/stop", "alice"), Inbound { is_dm: false, ..dm("/stop", "alice") }] {
        assert!(ch.ctx.receive(ch.clone(), msg).await);
    }
    let of = |key: &str| state.db.lock().unwrap().group_chats(key);
    let mut both = of("fake7:g1:t2").unwrap();
    both.sort();
    assert_eq!(both, ["fake7:g1", "fake7:g1:t2"]);
    assert!(of("fake7:g1").is_some());
    assert!(of("fake7:chat-alice").is_none(), "a button pressed there does not make it a group");
    assert!(of("websocket:x").is_none());
    // What PUNI says on its own in a thread lands in that thread.
    ch.log.lock().unwrap().clear();
    channels::send_outbound(&state, "fake7", "g1:t2", "ping", &[], &[]).await.unwrap();
    assert_eq!(ch.log.lock().unwrap()[0], Sent::Msg(OutKind::Answer, "ping".into(), json!({ "thread": ":t2" })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_and_flags() {
    // Command replies follow the app's language; these tests check the English ones.
    punibot_core::island::set_lang("en");
    let (state, made) = setup("fake2", json!({ "enabled": true, "token": "ok", "allowFrom": ["*"], "streaming": true, "sendToolHints": false })).await;
    let ch = made.lock().unwrap()[0].clone();
    assert!(ch.ctx.receive(ch.clone(), dm("use a tool", "bob")).await);
    let log = wait_for(&ch.log, |l| l.contains(&Sent::Finished)).await;
    assert!(!log.iter().any(|s| matches!(s, Sent::Msg(OutKind::ToolHint, _, _))), "{log:?}");
    assert!(log.contains(&Sent::Stream("Looking.".into(), true)), "{log:?}");
    assert!(log.contains(&Sent::Stream("done".into(), true)), "{log:?}");
    let _ = state;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fatal_errors_show_as_failed() {
    // Command replies follow the app's language; these tests check the English ones.
    punibot_core::island::set_lang("en");
    let (state, _) = setup("fake3", json!({ "enabled": true, "token": "bad" })).await;
    for _ in 0..50 {
        if state.channels.status("fake3").await.state == ChannelState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let st = state.channels.status("fake3").await;
    assert_eq!((st.state, st.error.as_deref()), (ChannelState::Failed, Some("token rejected")));
    let mut cfg = state.config.read().await.clone();
    cfg.channels.insert("fake3".into(), json!({ "enabled": false, "token": "bad" }));
    state.channels.sync_channel(&state, &cfg, "fake3").await;
    assert_eq!(state.channels.status("fake3").await.state, ChannelState::Stopped);
    cfg.channels.insert("nope".into(), json!({ "enabled": true }));
    state.channels.sync_channel(&state, &cfg, "nope").await;
    assert_eq!(state.channels.status("nope").await.state, ChannelState::Unsupported);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_login_saves_settings_and_starts_the_channel() {
    // Command replies follow the app's language; these tests check the English ones.
    punibot_core::island::set_lang("en");
    let (state, made) = setup("fake4", json!({ "enabled": true })).await;
    state.channels.start_login(&state, "fake4", serde_json::Map::new()).unwrap();
    let mut saw_qr = false;
    for _ in 0..100 {
        match state.channels.login_step("fake4") {
            Some(LoginStep::Qr { data, .. }) => {
                assert_eq!(data, "fake://qr");
                saw_qr = true;
            }
            Some(LoginStep::AskCode(_)) => {
                state.channels.login_answer("fake4", " 42 ");
            }
            Some(LoginStep::Done(_)) => break,
            Some(LoginStep::Failed(e)) => panic!("{e}"),
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_qr);
    assert_eq!(state.channels.login_step("fake4"), Some(LoginStep::Done("Signed in.".into())));
    let cfg = state.config.read().await.clone();
    assert_eq!(cfg.channels["fake4"]["token"], "tok-42");
    assert_eq!(cfg.channels["fake4"]["dm"]["enabled"], true);
    // The channel was restarted with the new settings.
    assert!(made.lock().unwrap().iter().any(|c| c.ctx.str("token") == "tok-42"));
}
