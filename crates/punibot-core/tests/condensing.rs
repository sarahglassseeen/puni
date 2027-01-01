//! Shortening a conversation without a turn around it: what one turn has
//! condensed is what later turns send, and a checkpoint is asked for at the end
//! of the very request that is in the provider's cache.

use punibot_core::config::{resolve_model_runtime, Config, ProviderConfig};
use punibot_core::context::{self, Compact, Keep, Live};
use punibot_core::context_condense::condense_for;
use punibot_core::db::{DbStore, StoredMessage};
use punibot_core::state::{AppState, TemporaryChat, WorkspaceScope};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

const KEY: &str = "websocket:condensing";

fn message(role: &str, content: &str, at: i64) -> StoredMessage {
    StoredMessage { role: role.into(), content: content.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: 1_800_000_000_000 + at * 1_000, unseen: None }
}

/// A request and `n` steps of work on it.
fn work(from: usize, n: usize) -> Vec<StoredMessage> {
    let mut out = vec![message("user", &format!("Request {from}: tidy up the parser"), from as i64)];
    for i in from..from + n {
        let mut call = message("assistant", if i % 4 == 0 { "Looking further." } else { "" }, i as i64);
        call.tool_calls = Some(json!([{ "id": format!("c{i}"), "type": "function", "function": { "name": "read_file", "arguments": json!({ "path": format!("src/{i}.rs") }).to_string() } }]));
        let mut result = message("tool", &format!("{i} {}", "let x = 1;\n".repeat(if i % 3 == 0 { 900 } else { 60 })), i as i64);
        (result.tool_call_id, result.name) = (Some(format!("c{i}")), Some("read_file".into()));
        out.extend([call, result]);
    }
    out.push(message("assistant", "Done so far.", (from + n) as i64));
    out
}

fn state(name: &str, api_base: &str) -> (Arc<AppState>, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("punibot-{name}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(api_base.into()), api_key: Some("test".into()), ..Default::default() });
    (AppState::new(cfg, DbStore::open(&root.join("s.sqlite3")).unwrap()), root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_turns_send_what_was_condensed() {
    let (state, root) = state("condense", "http://127.0.0.1:9/v1");
    let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
    state.db.lock().unwrap().ensure_session(KEY, Some(&scope), None).unwrap();
    state.temporary_chats.write().await.insert("t".into(), TemporaryChat { scope, model_messages: Vec::new(), archive: Default::default(), thread_events: Vec::new() });
    for temporary in [None, Some("t")] {
        let store = async |msgs: Vec<StoredMessage>| match temporary {
            Some(t) => state.temporary_chats.write().await.get_mut(t).unwrap().model_messages.extend(msgs),
            None => msgs.iter().for_each(|m| state.db.lock().unwrap().append_message(KEY, m).unwrap()),
        };
        let wire = async || {
            let (history, archive) = context::load(&state, KEY, temporary).await;
            (context::wire_from(&history, &archive, false, None), history, archive)
        };
        store(work(0, 40)).await;
        let (mut sent, _, archive) = wire().await;
        let mut marks = archive.condensed;
        for (from, room) in [(100, 24_000), (200, 24_000), (300, 24_000)] {
            let whole = context::messages_tokens(&sent);
            let r = condense_for(&mut sent, room, &mut marks).expect("condensed");
            assert!(r.before == whole && r.after < whole * 3 / 4, "{r:?}");
            context::remember_condensed(&state, KEY, temporary, &marks).await;
            // The next turn: the same bytes, and the new messages behind them.
            store(work(from, 30)).await;
            let (next, history, _) = wire().await;
            assert_eq!(next[..sent.len()], sent[..], "after the turn before {from}");
            assert!(next.len() > sent.len() && history.iter().filter(|m| m.role == "tool").all(|m| !m.content.contains("left out")), "the messages themselves stay whole");
            sent = next;
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

const SUMMARY: &str = "## Goal\nTidy up the parser.\n\n## Done\nThe files were read one after the other, nothing is changed yet.\n\n## Open\nThe rest.";

/// Answers every request with a checkpoint and keeps what was asked.
async fn summariser(log: Arc<Mutex<Vec<Value>>>) -> String {
    slow_summariser(log, Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)), "stop").await
}

/// The same, once `go` lets it, and with `end` as the reason why the reply
/// ends. After one that broke off it takes no more requests.
async fn slow_summariser(log: Arc<Mutex<Vec<Value>>>, go: Arc<Semaphore>, end: &'static str) -> String {
    server(log, go, end, |_| json!({ "content": SUMMARY })).await
}

/// The same with an answer of its own to every request: `answer` gives the
/// words, or the calls.
async fn server(log: Arc<Mutex<Vec<Value>>>, go: Arc<Semaphore>, end: &'static str, answer: impl Fn(&Value) -> Value + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, go, answer) = (log.clone(), go.clone(), answer.clone());
            tokio::spawn(async move {
                let (mut buf, mut tmp) = (Vec::new(), [0u8; 8192]);
                let request = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    buf.extend_from_slice(&tmp[..n]);
                    let body = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| &buf[p + 4..]);
                    if let Some(v) = body.and_then(|b| serde_json::from_slice::<Value>(b).ok()) {
                        break v;
                    }
                    if n == 0 {
                        break Value::Null;
                    }
                };
                let delta = answer(&request);
                let nth = {
                    let mut log = log.lock().unwrap();
                    log.push(request);
                    log.len()
                };
                go.acquire().await.unwrap().forget();
                let end = if delta["tool_calls"].is_array() { "tool_calls" } else { end };
                let words = json!({ "choices": [{ "delta": delta }] });
                let (status, body) = if end != "insufficient_system_resource" || nth == 1 {
                    (200, format!("data: {words}\n\ndata: {}\n\ndata: [DONE]\n\n", json!({ "choices": [{ "delta": {}, "finish_reason": end }] })))
                } else {
                    (402, r#"{"error":{"message":"Insufficient Balance"}}"#.to_string())
                };
                let _ = sock.write_all(format!("HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkpoint_is_asked_for_in_words_only() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (state, root) = state("checkpoint", &summariser(log.clone()).await);
    state.db.lock().unwrap().ensure_session(KEY, None, None).unwrap();
    for m in work(0, 40) {
        state.db.lock().unwrap().append_message(KEY, &m).unwrap();
    }
    let (history, archive) = context::load(&state, KEY, None).await;
    let mut live = context::wire_from(&history, &archive, false, None);
    let mut marks = archive.condensed;
    condense_for(&mut live, 24_000, &mut marks).unwrap();
    context::remember_condensed(&state, KEY, None, &marks).await;

    let rt = resolve_model_runtime(&*state.config.read().await, None);
    let tools = [json!({ "type": "function", "function": { "name": "read_file", "description": "Read", "parameters": { "type": "object", "properties": {} } } })];
    let (_open, cancel) = tokio::sync::watch::channel(false);
    let c = Compact { session_key: KEY, temporary: None, keep: Keep::Tail(context::kept_tail(20_000)), live: Some(Live { system: "S", tools: &tools, messages: &live, size: context::messages_tokens(&live) }), focus: "", cancel };
    let archive = context::compact(&state, &rt, c).await.unwrap().expect("a checkpoint");
    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "asked once");
        let sent = log[0]["messages"].as_array().unwrap();
        assert_eq!(sent.len(), live.len() + 2, "the system prompt, the conversation as it was, the question");
        assert_eq!(sent[1]["content"], live[0]["content"]);
        assert_eq!(log[0]["tool_choice"], "none", "in the middle of work a model would go on with it");
        assert_eq!(log[0]["tools"].as_array().unwrap().len(), 1, "the tools stay in the request, for the cache");
    }
    // The checkpoint takes the place of what was condensed.
    assert!(archive.condensed.is_empty() && archive.summary.contains("Tidy up the parser."));
    let (history, loaded) = context::load(&state, KEY, None).await;
    assert_eq!(loaded, archive);
    let after = context::wire_from(&history, &loaded, false, None);
    assert_eq!(after.len(), history.len() - archive.upto + 1);
    let _ = std::fs::remove_dir_all(root);
}

/// A chat with work in it and a summary of it on the way: the server holds its
/// answer back until `go` gets a permit.
struct Waiting {
    state: Arc<AppState>,
    root: std::path::PathBuf,
    go: Arc<Semaphore>,
    log: Arc<Mutex<Vec<Value>>>,
    summary: tokio::task::JoinHandle<Result<Option<String>, String>>,
}

async fn summary_under_way(name: &str, temporary: bool) -> Waiting {
    let (log, go) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Semaphore::new(0)));
    let (state, root) = state(name, &slow_summariser(log.clone(), go.clone(), "stop").await);
    let mut said = work(0, 20);
    said.extend(work(100, 20));
    if temporary {
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        state.temporary_chats.write().await.insert("condensing".into(), TemporaryChat { scope, model_messages: said, archive: Default::default(), thread_events: Vec::new() });
    } else {
        let db = state.db.lock().unwrap();
        db.ensure_session(KEY, None, None).unwrap();
        for m in &said {
            db.append_message(KEY, m).unwrap();
            if m.role == "user" {
                db.append_thread_event(KEY, Some("t"), 1, &json!({ "event": "user_message", "text": m.content, "created_at_ms": m.created_at_ms }), m.created_at_ms).unwrap();
            }
        }
    }
    let rt = resolve_model_runtime(&*state.config.read().await, None);
    let st = state.clone();
    let summary = tokio::spawn(async move { context::compact_session(&st, KEY, &rt, Keep::Tail(1_000), "").await });
    let w = Waiting { state, root, go, log, summary };
    w.asked(1).await;
    w
}

impl Waiting {
    /// Until the model has been asked `n` times.
    async fn asked(&self, n: usize) {
        for _ in 0..1_000 {
            if self.log.lock().unwrap().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the model was not asked");
    }

    async fn wire(&self, temporary: bool) -> Vec<String> {
        let (history, archive) = context::load(&self.state, KEY, temporary.then_some("condensing")).await;
        context::wire_from(&history, &archive, false, None).iter().map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
    }
}

/// `/new` while `/compact` waits for the model: the summary is of a
/// conversation that is over, and must not stand in front of the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_ends_with_its_conversation() {
    for temporary in [false, true] {
        let w = summary_under_way("ended", temporary).await;
        punibot_core::commands::reset_session(&w.state, "condensing", KEY, temporary).await.unwrap();
        // It does not wait for the model any more, and nobody is told.
        let done = tokio::time::timeout(Duration::from_secs(20), w.summary).await.expect("the call was stopped").unwrap();
        assert_eq!(done, Err(String::new()));
        w.go.add_permits(100);
        let _ = std::fs::remove_dir_all(w.root);
    }
}

/// What was summed up is not there any more when the summary comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_is_not_put_in_front_of_another_conversation() {
    use punibot_core::sessions::{truncate_from, Truncated};
    let pair = || [message("user", "chào", 900), message("assistant", "Chào bạn.", 901)];
    for temporary in [false, true] {
        let mut w = summary_under_way("another", temporary).await;
        if temporary {
            w.state.temporary_chats.write().await.get_mut("condensing").unwrap().model_messages = pair().into();
        } else {
            let edited = message("user", "Request 100: tidy up the parser", 100);
            assert_eq!(truncate_from(&w.state, KEY, edited.created_at_ms, &edited.content).await, Truncated::Done);
            pair().iter().for_each(|m| w.state.db.lock().unwrap().append_message(KEY, m).unwrap());
        }
        w.go.add_permits(100);
        assert!((&mut w.summary).await.unwrap().is_err_and(|why| !why.is_empty()));
        let sent = w.wire(temporary).await;
        assert_eq!(sent.len(), if temporary { 2 } else { 44 });
        assert!(sent[sent.len() - 2].ends_with("chào") && sent[sent.len() - 1] == "Chào bạn.", "{sent:?}");
        assert!(w.state.db.lock().unwrap().get_metadata(KEY).get("archived_upto").is_none());
        let _ = std::fs::remove_dir_all(w.root);
    }
    // What came behind it meanwhile does no harm.
    let mut w = summary_under_way("behind", false).await;
    pair().iter().for_each(|m| w.state.db.lock().unwrap().append_message(KEY, m).unwrap());
    w.go.add_permits(100);
    assert!((&mut w.summary).await.unwrap().unwrap().is_some());
    let sent = w.wire(false).await;
    assert!(sent.len() < 20 && sent[0].contains("Tidy up the parser.") && sent[sent.len() - 1] == "Chào bạn.", "{sent:?}");
    let _ = std::fs::remove_dir_all(w.root);
}

/// `/compact` twice, or in the middle of a turn that sums up as well: the
/// conversation is the same, so the one that comes second has not failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_two_summaries_of_one_conversation_the_first_counts() {
    for temporary in [false, true] {
        let mut w = summary_under_way("twice", temporary).await;
        let (st, rt) = (w.state.clone(), resolve_model_runtime(&*w.state.config.read().await, None));
        let second = tokio::spawn(async move { context::compact_session(&st, KEY, &rt, Keep::Tail(4_000), "").await });
        w.asked(2).await;
        w.go.add_permits(100);
        let (one, two) = ((&mut w.summary).await.unwrap().unwrap().expect("a summary"), second.await.unwrap().unwrap().expect("a summary"));
        assert_eq!(one, two);
        let (_, archive) = context::load(&w.state, KEY, temporary.then_some("condensing")).await;
        assert_eq!(archive.summary, one);
        let sent = w.wire(temporary).await;
        assert!(sent.len() < 20 && sent.iter().filter(|m| m.contains("Tidy up the parser.")).count() == 1, "{sent:?}");
        let _ = std::fs::remove_dir_all(w.root);
    }
}

/// `/compact` ends in the middle of a turn, which then gets too long: it goes on
/// with that checkpoint, and nobody sums up or leaves out anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_goes_on_with_the_checkpoint_written_meanwhile() {
    let (log, chat) = (Arc::new(Mutex::new(Vec::new())), Arc::new(OnceLock::<Arc<AppState>>::new()));
    let there = chat.clone();
    let answer = move |req: &Value| {
        let msgs = req["messages"].as_array().unwrap();
        if msgs.iter().any(|m| m["role"] == "tool") || !msgs.iter().any(|m| m["content"].to_string().contains("đọc part.txt")) {
            return json!({ "content": "Xong." });
        }
        let checkpoint = |m: &mut serde_json::Map<String, Value>| {
            m.insert("archived_summary".into(), json!(SUMMARY));
            m.insert("archived_upto".into(), json!(4));
        };
        there.get().unwrap().db.lock().unwrap().update_metadata(KEY, checkpoint).unwrap();
        json!({ "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": "read_file", "arguments": "{\"path\":\"part.txt\"}" } }] })
    };
    let (state, root) = state("meanwhile", &server(log.clone(), Arc::new(Semaphore::new(100)), "stop", answer).await);
    let _ = chat.set(state.clone());
    {
        let mut cfg = state.config.write().await;
        cfg.agents.defaults.auto_title = false;
        cfg.agents.defaults.context_window_tokens = 40_000;
    }
    std::fs::write(root.join("workspace").join("part.txt"), "Một dòng chữ bình thường trong tệp.\n".repeat(330)).unwrap();
    let say = async |words: String| {
        let mut bus = state.subscribe();
        let input = punibot_core::commands::UserInput { chat_id: "condensing".into(), text: words, attachments: vec![], model_preset: None, voice: false };
        punibot_core::commands::submit(&state, input).await;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(30), bus.recv()).await.expect("the turn ends").unwrap();
            if ev.payload["event"] == "turn_end" {
                assert_eq!(ev.payload["outcome"], "completed");
                return;
            }
        }
    };
    say("chào".into()).await;
    // A long text in front, so that the file is what makes it too long.
    let first = log.lock().unwrap()[0].clone();
    let size = context::messages_tokens(first["messages"].as_array().unwrap()) + first["tools"].as_array().unwrap().iter().map(|t| context::estimate_tokens(&t.to_string())).sum::<usize>();
    let most = context::budget(&resolve_model_runtime(&*state.config.read().await, None)).compact_at;
    let line = "A line of the log the user has pasted.\n";
    say(line.repeat((most - 1_000 - size) * 4 / line.len())).await;
    say("đọc part.txt".into()).await;
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 4, "nobody was asked for a summary");
    let sent: Vec<String> = log[3]["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap_or("").to_string()).collect();
    assert!(sent[1].starts_with("[Checkpoint of the conversation") && sent[1].contains("Tidy up the parser."), "{}", sent[1]);
    assert!(sent[2].contains("đọc part.txt") && sent[4].contains("Một dòng chữ") && !log[3]["messages"].to_string().contains("the user has pasted"));
    let _ = std::fs::remove_dir_all(root);
}

/// A chat an older version left with the checkpoint of a longer conversation.
#[tokio::test]
async fn a_checkpoint_longer_than_its_chat_is_thrown_away() {
    let (state, root) = state("longer", "http://127.0.0.1:9/v1");
    let archive = |upto: usize| {
        state.db.lock().unwrap().update_metadata(KEY, |m| {
            m.insert("archived_summary".into(), json!("They talked about tea."));
            m.insert("archived_upto".into(), json!(upto));
        })
    };
    state.db.lock().unwrap().ensure_session(KEY, None, None).unwrap();
    for i in 0..4 {
        state.db.lock().unwrap().append_message(KEY, &message(["user", "assistant"][i % 2], &format!("câu {i}"), i as i64)).unwrap();
    }
    archive(6).unwrap();
    assert_eq!(context::load(&state, KEY, None).await.1, Default::default());
    // Nor does it come back once the chat has grown that long.
    for i in 4..8 {
        state.db.lock().unwrap().append_message(KEY, &message(["user", "assistant"][i % 2], &format!("câu {i}"), i as i64)).unwrap();
    }
    let (history, loaded) = context::load(&state, KEY, None).await;
    assert_eq!(context::wire_from(&history, &loaded, false, None).len(), 8);
    // One that stands for the whole chat is as it should be.
    archive(8).unwrap();
    assert_eq!(context::load(&state, KEY, None).await.1.upto, 8);
    let _ = std::fs::remove_dir_all(root);
}

/// The server broke the summary off and does not write the rest: what is still
/// to be done stands at its end, so the messages stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn half_a_summary_replaces_nothing() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (state, root) = state("half", &slow_summariser(log.clone(), Arc::new(Semaphore::new(100)), "insufficient_system_resource").await);
    state.db.lock().unwrap().ensure_session(KEY, None, None).unwrap();
    for m in work(0, 40) {
        state.db.lock().unwrap().append_message(KEY, &m).unwrap();
    }
    let rt = resolve_model_runtime(&*state.config.read().await, None);
    let done = context::compact_session(&state, KEY, &rt, Keep::Tail(1_000), "").await;
    assert!(done.is_err(), "{done:?}");
    assert!(log.lock().unwrap().len() >= 2, "the rest was asked for");
    let (history, archive) = context::load(&state, KEY, None).await;
    assert_eq!((history.len(), archive.upto), (82, 0));
    let _ = std::fs::remove_dir_all(root);
}
