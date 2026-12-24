//! Shortening a conversation without a turn around it: what one turn has
//! condensed is what later turns send, and a checkpoint is asked for at the end
//! of the very request that is in the provider's cache.

use punibot_core::config::{resolve_model_runtime, Config, ProviderConfig};
use punibot_core::context::{self, Compact, Keep, Live};
use punibot_core::context_condense::condense_for;
use punibot_core::db::{DbStore, StoredMessage};
use punibot_core::state::{AppState, TemporaryChat, WorkspaceScope};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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

/// Answers every request with a checkpoint and keeps what was asked.
async fn summariser(log: Arc<Mutex<Vec<Value>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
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
            log.lock().unwrap().push(request);
            let words = json!({ "choices": [{ "delta": { "content": "## Goal\nTidy up the parser.\n\n## Done\nThe files were read one after the other, nothing is changed yet.\n\n## Open\nThe rest." } }] });
            let body = format!("data: {words}\n\ndata: {}\n\ndata: [DONE]\n\n", json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }));
            let _ = sock.write_all(format!("HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            let _ = sock.shutdown().await;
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
