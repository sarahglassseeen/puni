//! The Telegram driver against a fake Bot API server (and a fake OpenAI
//! server for the agent): DM replies, pairing, group mention policy and
//! long replies split across messages.

use punibot_core::channels::{register_driver, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// Read one HTTP request: (path, body).
async fn read_request(sock: &mut TcpStream) -> Option<(String, Vec<u8>)> {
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
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let len = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            while buf.len() < pos + 4 + len {
                let n = sock.read(&mut tmp).await.ok()?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let end = (pos + 4 + len).min(buf.len());
            return Some((path, buf[pos + 4..end].to_vec()));
        }
    }
}

async fn respond(sock: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
    let _ = sock.shutdown().await;
}

// ---------------------------------------------------------------------------
// Fake OpenAI server

async fn fake_llm(reply: String, log: Arc<Mutex<Vec<Value>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let reply = reply.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let Some((_, body)) = read_request(&mut sock).await else { return };
                log.lock().unwrap().push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                let mut sse = String::new();
                let chars: Vec<char> = reply.chars().collect();
                for piece in chars.chunks(700) {
                    let t: String = piece.iter().collect();
                    sse.push_str(&format!("data: {}\n\n", json!({"choices": [{"delta": {"content": t}}]})));
                }
                sse.push_str(&format!("data: {}\n\n", json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})));
                sse.push_str("data: [DONE]\n\n");
                // Trickle the stream so the channel shows (and edits) a preview.
                let head = format!("HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", sse.len());
                let _ = sock.write_all(head.as_bytes()).await;
                for event in sse.split_inclusive("\n\n") {
                    let _ = sock.write_all(event.as_bytes()).await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

// ---------------------------------------------------------------------------
// Fake Bot API server

#[derive(Default)]
struct FakeBot {
    updates: Mutex<VecDeque<Value>>,
    /// (method, JSON body) of every call.
    log: Mutex<Vec<(String, Value)>>,
    next_message: AtomicI64,
    next_update: AtomicI64,
    /// It has had enough once ("busy.pdf").
    was_busy: AtomicBool,
    /// Changes of a message with "lost change" in it that have come so far: the first
    /// three get no answer.
    changes: AtomicI64,
}

impl FakeBot {
    fn push(&self, mut update: Value) {
        update["update_id"] = self.next_update.fetch_add(1, Ordering::SeqCst).into();
        self.updates.lock().unwrap().push_back(update);
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.log.lock().unwrap().clone()
    }

    /// Text messages (sent or edited) in a chat.
    fn texts(&self, chat: i64) -> Vec<(String, Value)> {
        self.calls().into_iter().filter(|(m, b)| (m == "sendMessage" || m == "editMessageText") && b["chat_id"] == json!(chat)).collect()
    }

    async fn wait_for(&self, what: &str, pred: impl Fn(&(String, Value)) -> bool) -> (String, Value) {
        for _ in 0..400 {
            if let Some(c) = self.calls().into_iter().find(|c| pred(c)) {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {what}; calls: {:#?}", self.calls());
    }

    async fn handle(self: Arc<Self>, mut sock: TcpStream) {
        let Some((path, body)) = read_request(&mut sock).await else { return };
        let method = path.rsplit('/').next().unwrap_or("").to_string();
        assert!(path.starts_with(&format!("/bot{TOKEN}/")), "unexpected path {path}");
        let words = String::from_utf8_lossy(&body).to_string();
        let refused = words.contains("filename=\"refused.pdf\"");
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if method != "getUpdates" {
            self.log.lock().unwrap().push((method.clone(), body.clone()));
        }
        if refused {
            let no = json!({ "ok": false, "error_code": 413, "description": "Request Entity Too Large" });
            return respond(&mut sock, 413, "application/json", &no.to_string()).await;
        }
        if words.contains("filename=\"lost.pdf\"") || words.contains("lost words") {
            // It has all of it, and hangs up without an answer.
            return;
        }
        if method == "editMessageText" && words.contains("lost change") && self.changes.fetch_add(1, Ordering::SeqCst) < 3 {
            return;
        }
        if words.contains("filename=\"busy.pdf\"") && !self.was_busy.swap(true, Ordering::SeqCst) {
            let no = json!({ "ok": false, "error_code": 429, "description": "Too Many Requests: retry after 1", "parameters": { "retry_after": 1 } });
            return respond(&mut sock, 429, "application/json", &no.to_string()).await;
        }
        let result = match method.as_str() {
            "getMe" => json!({ "id": 999, "is_bot": true, "username": "testbot", "first_name": "Test" }),
            "getUpdates" => {
                let mut out = Vec::new();
                for _ in 0..20 {
                    out.extend(self.updates.lock().unwrap().drain(..));
                    if !out.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Value::Array(out)
            }
            "sendMessage" => json!({ "message_id": self.next_message.fetch_add(1, Ordering::SeqCst), "chat": { "id": body["chat_id"] }, "date": 1 }),
            "editMessageText" => json!({ "message_id": body["message_id"], "chat": { "id": body["chat_id"] }, "date": 1 }),
            _ => json!(true),
        };
        respond(&mut sock, 200, "application/json", &json!({ "ok": true, "result": result }).to_string()).await;
    }
}

async fn fake_bot() -> (Arc<FakeBot>, String) {
    let bot = Arc::new(FakeBot { next_message: AtomicI64::new(1000), next_update: AtomicI64::new(1), ..Default::default() });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let b = bot.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(b.clone().handle(sock));
        }
    });
    (bot, format!("http://{addr}"))
}

// ---------------------------------------------------------------------------
// Harness

struct Harness {
    bot: Arc<FakeBot>,
    llm: Arc<Mutex<Vec<Value>>>,
    state: Arc<AppState>,
}

static MESSAGE_ID: AtomicI64 = AtomicI64::new(1);

fn message(chat: Value, from: i64, text: &str) -> Value {
    json!({ "message": {
        "message_id": MESSAGE_ID.fetch_add(1, Ordering::SeqCst), "date": 1, "chat": chat,
        "from": { "id": from, "is_bot": false, "first_name": "User" }, "text": text,
    }})
}

fn dm(from: i64, text: &str) -> Value {
    message(json!({ "id": from, "type": "private" }), from, text)
}

fn group(chat: i64, from: i64, text: &str) -> Value {
    message(json!({ "id": chat, "type": "supergroup", "title": "G" }), from, text)
}

/// Who is approved stands in one file of the data folder: tests that change it
/// take turns.
static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn start(reply: &str) -> Harness {
    start_with(reply, json!({})).await
}

/// `extra`: settings that differ from the usual ones.
async fn start_with(reply: &str, extra: Value) -> Harness {
    static HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    let home = HOME.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("punibot-tg-{}", uuid_like()));
        std::fs::create_dir_all(&p).unwrap();
        std::env::set_var("PUNIBOT_HOME", &p);
        p
    });
    register_driver(Arc::new(punibot_channels::telegram::Factory));

    let llm = Arc::new(Mutex::new(Vec::new()));
    let llm_base = fake_llm(reply.to_string(), llm.clone()).await;
    let (bot, api_base) = fake_bot().await;

    let root = home.join(format!("case-{}", uuid_like()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert(
        "custom".to_string(),
        ProviderConfig { api_base: Some(llm_base), api_key: Some("test".to_string()), ..Default::default() },
    );
    let mut section = json!({
        "enabled": true, "token": TOKEN, "apiBase": api_base, "allowFrom": ["111"],
        "groupPolicy": "mention", "streaming": true, "streamEditInterval": 0.1,
    });
    for (k, v) in extra.as_object().unwrap() {
        section[k] = v.clone();
    }
    cfg.channels.insert("telegram".into(), section);
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    state.channels.sync_channel(&state, &cfg, "telegram").await;
    for _ in 0..200 {
        let s = state.channels.status("telegram").await;
        if s.state == ChannelState::Running {
            assert_eq!(s.detail.as_deref(), Some("bot @testbot"));
            return Harness { bot, llm, state };
        }
        assert_ne!(s.state, ChannelState::Failed, "{:?}", s.error);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("telegram channel did not start");
}

fn uuid_like() -> String {
    format!("{}-{}", std::process::id(), MESSAGE_ID.fetch_add(1, Ordering::SeqCst) + chrono_nanos())
}

fn chrono_nanos() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as i64).unwrap_or(0)
}

/// The turn is over once the "seen" reaction is cleared.
fn reaction_cleared(chat: i64) -> impl Fn(&(String, Value)) -> bool {
    move |(m, b)| m == "setMessageReaction" && b["chat_id"] == json!(chat) && b["reaction"] == json!([])
}

/// A message with these words in it.
fn said(chat: i64, words: &'static str) -> impl Fn(&(String, Value)) -> bool {
    move |(m, b)| m == "sendMessage" && b["chat_id"] == json!(chat) && b["text"].as_str().is_some_and(|t| t.contains(words))
}

// ---------------------------------------------------------------------------
// Tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_dm_gets_a_reply() {
    let h = start("Hi **there**").await;
    h.bot.push(dm(111, "hello"));
    h.bot.wait_for("the seen reaction", |(m, b)| m == "setMessageReaction" && b["reaction"][0]["emoji"] == "👀").await;
    h.bot.wait_for("the end of the turn", reaction_cleared(111)).await;
    let texts = h.bot.texts(111);
    let last = texts.last().expect("a reply");
    assert_eq!(last.1["text"], "Hi <b>there</b>", "{texts:#?}");
    assert_eq!(last.1["parse_mode"], "HTML");
    assert!(h.llm.lock().unwrap().iter().any(|r| r.to_string().contains("hello")));
    assert!(h.bot.calls().iter().any(|(m, _)| m == "deleteWebhook"));
}

/// The words are there, with the files that could go: whoever sent them hears
/// which one is missing, and nothing about it stands in the chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_cannot_go_is_told() {
    use punibot_core::channels::send_outbound;
    let h = start("should not be used").await;
    let dir = std::env::temp_dir().join(format!("punibot-tg-files-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [dir.join("refused.pdf"), dir.join("small.txt")];
    for f in &files {
        std::fs::write(f, "x").unwrap();
    }
    let sent = || h.bot.calls().into_iter().map(|c| c.0).filter(|m| m.starts_with("send")).collect::<Vec<String>>();
    let e = send_outbound(&h.state, "telegram", "111", "Here is the report", &files, &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without refused.pdf (Request Entity Too Large") && !e.contains("small.txt"), "{e}");
    assert_eq!(sent(), ["sendDocument", "sendDocument", "sendMessage"]);
    assert_eq!(h.bot.texts(111)[0].1["text"], "Here is the report");
    let e = send_outbound(&h.state, "telegram", "111", "", &files[..1], &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: refused.pdf ("), "{e}");
    let e = send_outbound(&h.state, "telegram", "111", "And this", &[dir.join("gone.txt")], &[]).await.unwrap_err();
    assert!(e.contains("without gone.txt (cannot be read"), "{e}");
    assert_eq!(sent().len(), 5);
    // With all its files it is a message like any other.
    send_outbound(&h.state, "telegram", "111", "With it", &files[1..], &[]).await.unwrap();
    assert_eq!(sent()[5..], ["sendDocument", "sendMessage"]);
}

/// A file that Telegram has got, but for which no answer came, may be there: it is
/// not sent again, neither by itself nor with its words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_may_be_there_is_not_sent_again() {
    use punibot_core::channels::send_outbound;
    punibot_core::island::set_lang("en");
    let h = start("should not be used").await;
    let dir = std::env::temp_dir().join(format!("punibot-tg-lost-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [dir.join("lost.pdf"), dir.join("busy.pdf")];
    for f in &files {
        std::fs::write(f, "x").unwrap();
    }
    let sent = || h.bot.calls().into_iter().map(|c| c.0).filter(|m| m.starts_with("send")).collect::<Vec<String>>();
    let e = send_outbound(&h.state, "telegram", "111", "Here it is", &files[..1], &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without lost.pdf (Telegram has got it, but never answered: it is not known whether it arrived"), "{e}");
    let e = send_outbound(&h.state, "telegram", "111", "", &files[..1], &[]).await.unwrap_err();
    assert!(e.starts_with("Not all of this is known to have arrived: lost.pdf ("), "{e}");
    assert_eq!(sent(), ["sendDocument", "sendMessage", "sendDocument"]);
    // Nor is it known of the words: they go once more, the file does not.
    let e = send_outbound(&h.state, "telegram", "111", "lost words", &files[..1], &[]).await.unwrap_err();
    assert!(e.starts_with("Telegram has got it, but never answered") && e.contains("; without lost.pdf ("), "{e}");
    assert_eq!(sent()[3..], ["sendDocument", "sendMessage", "sendMessage"]);
    // Telegram has not taken it yet: that can be tried again.
    send_outbound(&h.state, "telegram", "111", "With it", &files[1..], &[]).await.unwrap();
    assert_eq!(sent()[6..], ["sendDocument", "sendDocument", "sendMessage"]);
}

/// A text for which no answer came may be there. It goes once more, since an answer
/// that is lost would be worse, and not a third time. What stands behind it goes all
/// the same, and in the end it is told that nobody knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_that_may_be_there_goes_once_more() {
    use punibot_core::channels::{send_outbound, Target};
    punibot_core::island::set_lang("en");
    let h = start("should not be used").await;
    let long = format!("lost words {}\n\nTHE END", "word ".repeat(1000));
    // Which of the messages in a chat, sent or changed, have the end in them.
    let ends = |chat: i64| h.bot.texts(chat).iter().map(|(_, b)| b["text"].as_str().is_some_and(|t| t.ends_with("THE END"))).collect::<Vec<bool>>();
    let e = send_outbound(&h.state, "telegram", "301", &long, &[], &[]).await.unwrap_err();
    assert!(e.starts_with("This message went out, but it is not known whether the part that ends with "), "{e}");
    assert_eq!(ends(301), [false, false, true]);

    // An answer that is shown while it is written: once nobody knows whether its first
    // words are there, no others are put beside them before its end.
    let (telegram, _) = h.state.channels.get("telegram").await.unwrap();
    let to = |chat: &str| Target { chat_id: chat.into(), ..Default::default() };
    for words in ["lost words", "lost words, and"] {
        assert!(telegram.stream_update(&to("302"), "s1", words, false).await.is_err());
    }
    assert_eq!(ends(302), [false]);
    let e = telegram.stream_update(&to("302"), "s1", &long, true).await.unwrap_err();
    assert!(e.may_be_there(), "{e}");
    assert_eq!(ends(302), [false, false, false, true]);
    // Its first message is full while it is written: that one is not sent for ever.
    for done in [false, true] {
        assert_eq!(telegram.stream_update(&to("303"), "s2", &long, done).await.map_err(|e| e.may_be_there()), if done { Err(true) } else { Ok(()) });
    }
    assert_eq!(ends(303), [false, false, true, true]);
}

/// The first message of an answer is full while Telegram gives no answer for a while.
/// The change that completes it is made again before the answer goes on behind it: else
/// that message ended for good where it stood, with a hole behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_got_no_answer_is_made_again() {
    use punibot_core::channels::Target;
    punibot_core::island::set_lang("en");
    let h = start("should not be used").await;
    let (telegram, _) = h.state.channels.get("telegram").await.unwrap();
    let to = |chat: &str| Target { chat_id: chat.into(), ..Default::default() };
    let long = |begin: &str| format!("{begin} {}\n\nTHE END", "word ".repeat(1000));
    let ways = |chat: i64| h.bot.texts(chat).into_iter().map(|(m, _)| m).collect::<Vec<String>>();
    let words = |chat: i64, n: usize| h.bot.texts(chat)[n].1["text"].as_str().unwrap().matches("word").count();

    let text = long("lost change");
    telegram.stream_update(&to("304"), "s3", &text[..2000], false).await.unwrap();
    assert!(telegram.stream_update(&to("304"), "s3", &text, false).await.is_err());
    assert_eq!(ways(304), ["sendMessage", "editMessageText", "editMessageText", "editMessageText"], "nothing goes on behind it");
    for done in [false, true] {
        telegram.stream_update(&to("304"), "s3", &text, done).await.unwrap();
    }
    assert_eq!(ways(304)[4..], ["editMessageText", "sendMessage", "editMessageText"]);
    assert_eq!(words(304, 4) + words(304, 6), 1000, "every word stands in one of the two");

    // At its end nothing comes that could make it again: the rest goes all the same, and
    // it is told what nobody knows.
    telegram.stream_update(&to("305"), "s4", "one moment", false).await.unwrap();
    let e = telegram.stream_update(&to("305"), "s4", &long("lost words"), true).await.unwrap_err();
    assert!(e.may_be_there(), "{e}");
    assert_eq!(ways(305), ["sendMessage", "editMessageText", "editMessageText", "editMessageText", "sendMessage"]);
    assert!(h.bot.texts(305)[4].1["text"].as_str().unwrap().ends_with("THE END"));
}

/// A group that is let in as a whole talks to PUNI, but its members do not
/// decide who may do so in private.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_of_a_group_cannot_approve_themselves() {
    punibot_core::island::set_lang("en");
    let _turn = PAIRING.lock().await;
    let h = start_with("Hi there", json!({ "allowFrom": ["@Boss", "-1007", "*"], "groupPolicy": "allowlist" })).await;
    let code = punibot_core::pairing::generate_or_get_code("telegram", "333");

    // The command menu, which everybody sees, does not name the command.
    let (_, menu) = h.bot.wait_for("the command menu", |(m, _)| m == "setMyCommands").await;
    assert!(menu.to_string().contains("cancel_goal") && !menu.to_string().contains("pairing"), "{menu}");

    h.bot.push(group(-1007, 333, &format!("/pairing approve {code}")));
    let (_, body) = h.bot.wait_for("the answer in the group", said(-1007, "PUNI app")).await;
    assert!(!body["text"].as_str().unwrap().contains(&code), "{body}");
    // `*` lets him in, too, but not as somebody the owner knows.
    h.bot.push(dm(333, &format!("/pairing approve {code}")));
    h.bot.wait_for("the answer in private", said(333, "PUNI app")).await;
    assert!(!punibot_core::pairing::is_approved("telegram", "333"));

    // The owner is known by the username he wrote down, and by it alone.
    let mut boss = dm(444, &format!("/pairing approve {code}"));
    boss["message"]["from"]["username"] = json!("boss");
    h.bot.push(boss);
    h.bot.wait_for("the approval", said(444, "approved")).await;
    assert!(punibot_core::pairing::is_approved("telegram", "333"));
    assert!(h.llm.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
    let _turn = PAIRING.lock().await;
    let h = start("should not be used").await;
    h.bot.push(dm(222, "hi"));
    let (_, body) = h.bot.wait_for("the pairing reply", |(m, b)| m == "sendMessage" && b["chat_id"] == json!(222)).await;
    let text = body["text"].as_str().unwrap_or("");
    assert!(text.contains("pairing code"), "{text}");
    assert!(text.contains("<code>"), "the code is formatted: {text}");
    assert!(h.llm.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_message_needs_a_mention() {
    let h = start("Hi there").await;
    h.bot.push(group(-1001, 111, "hello everyone"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(h.bot.texts(-1001).is_empty(), "{:#?}", h.bot.calls());
    assert!(h.llm.lock().unwrap().is_empty());

    h.bot.push(group(-1001, 111, "@testbot what's up"));
    h.bot.wait_for("the end of the turn", reaction_cleared(-1001)).await;
    assert!(h.bot.texts(-1001).iter().any(|(_, b)| b["text"].as_str().is_some_and(|t| t.contains("Hi there"))));
    let llm = h.llm.lock().unwrap();
    assert_eq!(llm.len(), 1);
    let req = llm[0].to_string();
    assert!(req.contains("what's up") && !req.contains("@testbot"), "the mention is stripped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_replies_are_split() {
    let reply = (0..60).map(|i| format!("Paragraph {i}: {}", "word ".repeat(30).trim_end())).collect::<Vec<_>>().join("\n\n");
    let h = start(&reply).await;
    h.bot.push(dm(111, "write a lot"));
    h.bot.wait_for("the end of the turn", reaction_cleared(111)).await;
    let texts = h.bot.texts(111);
    for (_, b) in &texts {
        let t = b["text"].as_str().unwrap_or("");
        assert!(t.encode_utf16().count() <= 4096, "{} units", t.encode_utf16().count());
    }
    let edits = texts.iter().filter(|(m, _)| m == "editMessageText").count();
    assert!(edits >= 2, "the preview is edited while streaming: {texts:#?}");
    let sends = texts.iter().filter(|(m, _)| m == "sendMessage").count();
    assert!(sends >= 3, "{sends} messages for {} chars", reply.len());
    // Every paragraph ends up in a final (HTML) message.
    let finals: String = texts.iter().filter(|(_, b)| b["parse_mode"] == "HTML").map(|(_, b)| b["text"].as_str().unwrap_or("")).collect();
    for i in 0..60 {
        assert!(finals.contains(&format!("Paragraph {i}:")), "paragraph {i} missing");
    }
}
