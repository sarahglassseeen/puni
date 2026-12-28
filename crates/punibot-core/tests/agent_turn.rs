//! End-to-end check of one agent turn against a fake OpenAI-compatible server:
//! streaming text, one tool call, persistence, and the event bus.

use punibot_core::commands::{self, Submitted, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent};
use punibot_core::sessions;
use punibot_core::state::AppState;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn sse(chunks: &[serde_json::Value]) -> String {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// Serves `/v1/chat/completions`: the first call asks for `list_dir`, later calls answer in text.
async fn fake_openai(calls: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let calls = calls.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                // Read headers, then the body by Content-Length.
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        while buf.len() < pos + 4 + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        break;
                    }
                }
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    sse(&[json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_a",
                        "function": {"name": "list_dir", "arguments": "{\"path\": \".\"}"}}]}}]})])
                } else {
                    sse(&[
                        json!({"choices": [{"delta": {"content": "Hello "}}]}),
                        json!({"choices": [{"delta": {"content": "world"}}]}),
                        json!({"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 3}}),
                    ])
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn test_state(api_base: &str) -> (Arc<AppState>, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("punibot-test-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("hello.txt"), "hi").unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert(
        "custom".to_string(),
        ProviderConfig { api_base: Some(api_base.to_string()), api_key: Some("test".to_string()), ..Default::default() },
    );
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    (AppState::new(cfg, db), root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_turn_streams_runs_a_tool_and_persists() {
    let calls = Arc::new(AtomicUsize::new(0));
    let base = fake_openai(calls.clone()).await;
    let (state, root) = test_state(&base);
    let mut bus = state.subscribe();

    let chat_id = sessions::new_chat(&state, None).await;
    let submitted = commands::submit(
        &state,
        UserInput { chat_id: chat_id.clone(), text: "list files".into(), attachments: vec![], model_preset: None, voice: false },
    )
    .await;
    assert!(matches!(submitted, Submitted::Turn(_)));

    let mut deltas = String::new();
    let mut tool_done = false;
    let mut in_list = false;
    let mut outcome = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while outcome.is_none() {
        let ev = tokio::time::timeout_at(deadline, bus.recv()).await.expect("turn timed out").unwrap();
        if ev.chat_id.as_deref() != Some(chat_id.as_str()) {
            // The list of chats is read again once the new one is in it.
            if matches!(ev.parsed(), AgentEvent::SessionsChanged) {
                in_list |= sessions::list(&state, false).await.iter().any(|s| s.chat_id == chat_id);
            }
            continue;
        }
        match ev.parsed() {
            AgentEvent::Delta { text, .. } => deltas.push_str(&text),
            AgentEvent::Message { tool_events, .. } => {
                if tool_events.iter().any(|t| t.name == "list_dir" && t.status == "done") {
                    tool_done = true;
                }
            }
            AgentEvent::TurnEnd { outcome: o, .. } => outcome = Some(o),
            _ => {}
        }
    }
    assert_eq!(outcome.as_deref(), Some("completed"));
    assert_eq!(deltas, "Hello world");
    assert!(tool_done, "list_dir should have run");
    assert!(in_list, "a new chat stands in the list while it works");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Persisted: user, assistant tool call, tool result, final answer.
    let key = local_session_key(&chat_id);
    let msgs = sessions::messages(&state, &key).await;
    let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    assert!(msgs[2].content.contains("hello.txt"));
    assert_eq!(msgs[3].content, "Hello world");

    let stored = sessions::thread_events(&state, &key, 500).await;
    assert!(stored.iter().any(|e| matches!(AgentEvent::from_value(e), AgentEvent::TurnEnd { .. })));
    let listed = sessions::list(&state, false).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].display_title(), "list files");
    assert!(!listed[0].running);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_commands_reply_without_calling_the_model() {
    let calls = Arc::new(AtomicUsize::new(0));
    let base = fake_openai(calls.clone()).await;
    let (state, root) = test_state(&base);
    let mut bus = state.subscribe();
    let chat_id = sessions::new_chat(&state, None).await;

    let r = commands::submit(
        &state,
        UserInput { chat_id: chat_id.clone(), text: "/status".into(), attachments: vec![], model_preset: None, voice: false },
    )
    .await;
    assert_eq!(r, Submitted::Command);
    let ev = tokio::time::timeout(Duration::from_secs(5), bus.recv()).await.unwrap().unwrap();
    match ev.parsed() {
        AgentEvent::Message { text, side_channel, .. } => {
            assert!(side_channel);
            assert!(text.contains("fake-model"), "{text}");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(root);
}
