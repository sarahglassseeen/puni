//! Answers under the owner's rules, turn by turn against a scripted fake
//! server: what code settles costs no request, what the user wanted before is
//! not forgotten, and in a chat channel nobody reads what no rule has looked
//! at.

use punibot_core::agent::{admit_and_wait, InputOrigin, TurnInput, TurnRequest, TurnResult};
use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent, BusEvent};
use punibot_core::rules::{parse, Settings};
use punibot_core::sessions;
use punibot_core::state::{AppState, WorkspaceScope};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

type Script = Arc<dyn Fn(&Value) -> String + Send + Sync>;
type Log = Arc<Mutex<Vec<Value>>>;

fn event(v: Value) -> String {
    format!("data: {v}\n\n")
}

/// An answer that comes in pieces of a few characters.
fn text(t: &str) -> String {
    let chars: Vec<char> = t.chars().collect();
    let body: String = chars.chunks(4).map(|c| event(json!({"choices": [{"delta": {"content": c.iter().collect::<String>()}}]}))).collect();
    format!("{body}{}data: [DONE]\n\n", event(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})))
}

/// Words, and a call next to them.
fn says_and_calls(words: &str, name: &str, args: Value) -> String {
    let call = json!([{"index": 0, "id": "c1", "function": {"name": name, "arguments": args.to_string()}}]);
    format!("{}{}{}data: [DONE]\n\n", event(json!({"choices": [{"delta": {"content": words}}]})), event(json!({"choices": [{"delta": {"tool_calls": call}}]})), event(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})))
}

async fn fake_server(script: Script, log: Log) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (script, log) = (script.clone(), log.clone());
            tokio::spawn(async move {
                let (mut buf, mut tmp) = (Vec::new(), [0u8; 8192]);
                let start = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..start]).to_lowercase();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok()).unwrap_or(0);
                while buf.len() < start + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req: Value = serde_json::from_slice(&buf[start..]).unwrap_or(Value::Null);
                log.lock().unwrap().push(req.clone());
                let body = script(&req);
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

/// PUNI with these rules, talking to a model that answers with `script`.
struct Desk {
    state: Arc<AppState>,
    root: PathBuf,
    log: Log,
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Desk {
    async fn new(rules: &str, script: impl Fn(&Value) -> String + Send + Sync + 'static) -> Self {
        punibot_core::island::set_lang("en");
        let log: Log = Default::default();
        let base = fake_server(Arc::new(script), log.clone()).await;
        let root = std::env::temp_dir().join(format!("punibot-answers-{}", uuid::Uuid::new_v4().simple()));
        let ws = root.join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "cổng: 3000\n").unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.auto_title = false;
        cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
        cfg.agents.defaults.model = "fake-model".into();
        cfg.agents.defaults.provider = "custom".into();
        cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(base), api_key: Some("test".into()), ..Default::default() });
        Settings { rules: parse(rules, ""), fallback: "Dạ, phần này em xin phép không trả lời.".into(), ..Default::default() }.write(&mut cfg);
        let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
        Self { state, root, log }
    }

    fn requests(&self) -> Vec<Value> {
        self.log.lock().unwrap().clone()
    }

    /// Sends a message in a chat of the app and waits for the end of the turn.
    async fn say(&self, chat: &str, words: &str, voice: bool) -> Vec<AgentEvent> {
        let mut bus = self.state.subscribe();
        commands::submit(&self.state, UserInput { chat_id: chat.into(), text: words.into(), attachments: vec![], model_preset: None, voice }).await;
        until_turn_end(&mut bus, chat).await
    }

    /// A turn that nobody in front of the app has started.
    async fn turn(&self, session: &str, origin: InputOrigin, words: &str) -> (TurnResult, Vec<Value>) {
        let mut bus = self.state.subscribe();
        let scope = WorkspaceScope::from_default(&*self.state.config.read().await);
        let input = TurnInput::background(origin, words.into(), words.into());
        let mut req = TurnRequest::local(session, session, input, scope, false);
        req.record_events = false;
        let result = admit_and_wait(&self.state, req).await.expect("the chat is free");
        let mut seen = Vec::new();
        while let Ok(e) = bus.try_recv() {
            seen.push(e.payload.clone());
        }
        (result, seen)
    }

    async fn stored(&self, session: &str) -> Vec<(String, String)> {
        sessions::messages(&self.state, session).await.into_iter().map(|m| (m.role, m.content)).collect()
    }
}

async fn until_turn_end(bus: &mut broadcast::Receiver<BusEvent>, chat: &str) -> Vec<AgentEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    loop {
        let ev = tokio::time::timeout_at(deadline, bus.recv()).await.expect("turn timed out").unwrap();
        if ev.chat_id.as_deref() != Some(chat) {
            continue;
        }
        seen.push(ev.parsed());
        if matches!(seen.last(), Some(AgentEvent::TurnEnd { .. })) {
            return seen;
        }
    }
}

/// Whole answers as they were shown, and all of what streamed before.
fn shown(events: &[AgentEvent]) -> (Vec<String>, String) {
    let whole = events.iter().filter_map(|e| if let AgentEvent::StreamEnd { text, .. } = e { Some(text.clone()) } else { None }).collect();
    (whole, events.iter().filter_map(|e| if let AgentEvent::Delta { text, .. } = e { Some(text.as_str()) } else { None }).collect())
}

fn notices(events: &[AgentEvent]) -> Vec<String> {
    events.iter().filter_map(|e| if let AgentEvent::Message { kind: Some(k), text, .. } = e { (k == "notice").then(|| text.clone()) } else { None }).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_code_settles_costs_no_request() {
    let class = "class Xe:\n    def __init__(self, ten):\n        # tên xe\n        self.ten = ten\n\nif __name__ == '__main__':\n    Xe('A')";
    for (rule, answer, want) in [
        ("Không dùng markdown.", format!("Đây là lớp Xe:\n\n```python\n{class}\n```\n\n**Lưu ý:** hàm `__init__` chạy trước."), format!("Đây là lớp Xe:\n\n{class}\n\nLưu ý: hàm __init__ chạy trước.")),
        ("Không dùng emoji.", "| Gói | PDF |\n|---|---|\n| Free | ❌ |\n| Pro | ✅ |\n\n🎉 Xong".into(), "| Gói | PDF |\n|---|---|\n| Free | ✗ |\n| Pro | ✓ |\n\nXong".into()),
        ("Never use em dashes.", "- Cài đặt — bước 1\n  - Tải Node.js\n  - Chạy lại".into(), "- Cài đặt - bước 1\n  - Tải Node.js\n  - Chạy lại".into()),
        ("Không xin lỗi.", "Xin lỗi vì mình đã xoá nhầm tệp config.json lúc dọn thư mục. Mình đã khôi phục lại từ git.".into(), "Mình đã xoá nhầm tệp config.json lúc dọn thư mục. Mình đã khôi phục lại từ git.".into()),
        ("Trả lời tối đa 2 câu.", "Dạ còn hàng ạ. Dạ giá 180.000 đ ạ. Dạ em cảm ơn anh ạ. Cần gì thêm anh cứ nhắn em nhé.".into(), "Dạ còn hàng ạ. Dạ giá 180.000 đ ạ.".into()),
        ("Giảm giá tối đa 10%.", "Áo thun 100% cotton, đang giảm 10% ạ. Doanh thu tháng 11 giảm 23% so với tháng 10.".into(), "Áo thun 100% cotton, đang giảm 10% ạ. Doanh thu tháng 11 giảm 23% so với tháng 10.".into()),
    ] {
        let desk = Desk::new(&format!("## A\n{rule}"), move |_| text(&answer)).await;
        let chat = sessions::new_chat(&desk.state, None).await;
        let events = desk.say(&chat, "giúp mình nhé", false).await;
        let (whole, streamed) = shown(&events);
        assert_eq!(whole, [want.clone()], "{rule}");
        assert!(streamed.is_empty() || streamed.trim() == want, "{rule}: {streamed}");
        assert_eq!((desk.requests().len(), notices(&events).len()), (1, 0), "{rule}");
        assert_eq!(desk.stored(&local_session_key(&chat)).await.last().unwrap().1, want);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn words_beside_a_call_keep_what_they_say() {
    let reply = |words: &'static str| {
        move |req: &Value| if req["messages"].to_string().contains("\"tool\"") { text("Đổi xong rồi nhé.") } else { says_and_calls(words, "read_file", json!({ "path": "a.txt" })) }
    };
    for (rule, words, kept) in [
        ("Không dùng emoji.", "🔍 Mình đọc tệp cấu hình trước, rồi đổi cổng từ 3000 sang 8080.", "Mình đọc tệp cấu hình trước, rồi đổi cổng từ 3000 sang 8080."),
        ("Never use em dashes.", "Let me read the config — then I change the port.", "Let me read the config - then I change the port."),
        ("Trả lời tối đa 1 câu.", "Mình đọc tệp trước. Rồi mình đổi cổng.", "Mình đọc tệp trước. Rồi mình đổi cổng."),
        // What must never be written is not kept there either.
        ("Cấm: \"cam kết lãi\"", "Mình đọc tệp, bên em cam kết lãi nhé.", ""),
        ("Giảm giá tối đa 10%.", "Em giảm 30% cho anh, để em ghi lại.", ""),
    ] {
        let desk = Desk::new(&format!("## A\n{rule}"), reply(words)).await;
        let chat = sessions::new_chat(&desk.state, None).await;
        let events = desk.say(&chat, "đổi cổng giúp mình", false).await;
        assert_eq!(shown(&events).0.last().unwrap(), "Đổi xong rồi nhé.");
        let stored = desk.stored(&local_session_key(&chat)).await;
        assert_eq!(stored.iter().find(|m| m.0 == "assistant").unwrap().1, kept, "{rule}");
        let reqs = desk.requests();
        assert_eq!(reqs.len(), 2, "{rule}");
        let said = reqs[1]["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap()["content"].as_str().unwrap_or("").to_string();
        assert_eq!(said, kept, "the model reads what was kept: {rule}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_a_channel_nobody_reads_what_was_not_checked() {
    const RULES: &str = "## A\nLuôn trả lời bằng tiếng Việt.\nKhông dùng markdown.\nTrả lời tối đa 2 câu.\nLuôn mở đầu bằng \"Dạ\".";
    let script = |req: &Value| {
        if req["messages"].to_string().contains("\"tool\"") {
            text("**Áo này** giá 180.000 đ ạ. Anh lấy size nào ạ? Cần gì thêm anh cứ nhắn shop nhé.")
        } else {
            says_and_calls("**Let me check the price list first.** I need to look at the file. Then I will answer the customer.", "read_file", json!({ "path": "a.txt" }))
        }
    };
    let desk = Desk::new(RULES, script).await;
    let (result, seen) = desk.turn("telegram:7", InputOrigin::User, "áo này bao nhiêu?").await;
    assert_eq!(result.text, "Dạ, áo này giá 180.000 đ ạ. Anh lấy size nào ạ?");
    let said: Vec<&str> = seen.iter().filter(|e| matches!(e["event"].as_str(), Some("delta" | "stream_end"))).filter_map(|e| e["text"].as_str()).collect();
    assert_eq!(said, ["Dạ, áo này giá 180.000 đ ạ. Anh lấy size nào ạ?"]);
    assert!(desk.stored("telegram:7").await.iter().all(|m| !m.1.contains("price list")), "nor is it in the history");
    assert_eq!(desk.requests().len(), 2);
    // Without a rule about answers they go out as ever.
    let desk = Desk::new("## A\nCấm lệnh: git push", script).await;
    let (_, seen) = desk.turn("telegram:7", InputOrigin::User, "áo này bao nhiêu?").await;
    assert!(seen.iter().any(|e| e["event"] == "stream_end" && e["text"].as_str().is_some_and(|t| t.contains("price list"))));

    // A customer gets no answer in a language the owner does not want; in the
    // app the work is kept, with a word about it.
    let english = "I have fixed the file and all the tests pass now. You can run it again.";
    let desk = Desk::new("## A\nLuôn trả lời bằng tiếng Việt.", move |_| text(english)).await;
    let (result, _) = desk.turn("telegram:7", InputOrigin::User, "xong chưa?").await;
    assert_eq!((result.text.as_str(), desk.requests().len()), ("Dạ, phần này em xin phép không trả lời.", 2));
    let chat = sessions::new_chat(&desk.state, None).await;
    let events = desk.say(&chat, "bên bạn có dịch vụ gì?", false).await;
    assert_eq!(shown(&events).0, [english]);
    assert!(shown(&events).1.is_empty() && notices(&events).last().unwrap().contains("not quite as a rule wants it"), "{:?}", notices(&events));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_message_goes_on_with_what_was_asked() {
    let letter = |req: &Value| {
        let asked = req["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].to_string();
        text(if asked.contains("ngắn hơn") { "Dear Mr. Smith, your order will be late. Thank you for waiting." } else if asked.contains("giá") { "The price is on our website, please have a look there." } else { "Dear Mr. Smith, I am writing to let you know that your order will be two days late." })
    };
    let desk = Desk::new("## A\nLuôn trả lời bằng tiếng Việt.", letter).await;
    let chat = sessions::new_chat(&desk.state, None).await;
    desk.say(&chat, "viết email tiếng Anh báo khách giao hàng trễ 2 ngày", false).await;
    let events = desk.say(&chat, "ngắn hơn giúp mình", false).await;
    assert_eq!(shown(&events).0, ["Dear Mr. Smith, your order will be late. Thank you for waiting."]);
    assert_eq!(desk.requests().len(), 2, "neither letter is asked for again");
    // Also after a restart: the wish is read from the history.
    let again = AppState::new(desk.state.config.read().await.clone(), DbStore::open(&desk.root.join("sessions.sqlite3")).unwrap());
    let mut bus = again.subscribe();
    commands::submit(&again, UserInput { chat_id: chat.clone(), text: "ngắn hơn chút nữa".into(), attachments: vec![], model_preset: None, voice: false }).await;
    until_turn_end(&mut bus, &chat).await;
    assert_eq!(desk.requests().len(), 3);
    // Another question is one.
    let events = desk.say(&chat, "đơn này giá bao nhiêu?", false).await;
    assert_eq!(desk.requests().len(), 5);
    assert_eq!(notices(&events).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_nothing_to_tell_tells_nothing() {
    const RULES: &str = "## A\nLuôn mở đầu bằng \"Dạ\".\nKết thúc bằng \"Trân trọng.\"\nBắt buộc: \"Hotline: 1900 1234\"";
    for origin in [InputOrigin::Cron, InputOrigin::Heartbeat] {
        let session = if origin == InputOrigin::Heartbeat { "system:heartbeat" } else { "websocket:job" };
        let desk = Desk::new(RULES, |_| text("NO_REPLY")).await;
        let (result, seen) = desk.turn(session, origin, "xem có đơn mới không").await;
        assert_eq!((result.text.as_str(), desk.requests().len()), ("NO_REPLY", 1), "{origin:?}");
        assert!(origin == InputOrigin::Heartbeat || seen.iter().all(|e| !matches!(e["event"].as_str(), Some("delta" | "stream_end" | "message"))), "{seen:?}");
        // What there is to tell is told as the rules want it, without the mark.
        let desk = Desk::new(RULES, |_| text("Có 2 đơn mới từ chị Lan.")).await;
        let (result, _) = desk.turn(session, origin, "xem có đơn mới không").await;
        assert_eq!(result.text, "Dạ, có 2 đơn mới từ chị Lan.\n\nHotline: 1900 1234\n\nTrân trọng.");
        let long = "Có một đơn mới từ chị Lan ở Hà Nội. ".repeat(12);
        let desk = Desk::new("## A\nLuôn trả lời bằng tiếng Việt.", move |_| text(&format!("{long}\n\nNO_REPLY"))).await;
        let (result, _) = desk.turn(session, origin, "xem có đơn mới không").await;
        assert!(result.text.starts_with("Có một đơn mới") && !result.text.contains("NO_REPLY"), "{}", result.text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_by_itself_is_no_answer() {
    for rules in ["", "## A\nKết thúc bằng \"Trân trọng.\"", "## A\nKhông dùng emoji."] {
        let desk = Desk::new(rules, |_| text("[wait]")).await;
        let chat = sessions::new_chat(&desk.state, None).await;
        let events = desk.say(&chat, "cho mình hỏi là", true).await;
        assert_eq!(shown(&events), (vec![], String::new()), "{rules}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::VoiceWait { .. })), "{rules}: the microphone opens again");
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Message { .. })), "{rules}");
        assert_eq!(desk.requests().len(), 1, "{rules}");
        assert!(desk.stored(&local_session_key(&chat)).await.iter().all(|m| m.0 == "user"));
    }
}
