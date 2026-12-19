//! Agent-loop behaviour against a scripted fake OpenAI server: retries,
//! fallback to another model, continuation after the output limit, empty
//! replies, messages sent mid-turn, sustained goals, and the end of a chat.

use punibot_core::ask_user;
use punibot_core::coding::approval;
use punibot_core::commands::{self, Submitted, UserInput};
use punibot_core::config::{Config, ModelPresetConfig, ProviderConfig};
use punibot_core::context::estimate_tokens;
use punibot_core::context_report::context_report;
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent, BusEvent};
use punibot_core::sessions;
use punibot_core::state::AppState;
use punibot_core::workspaces::resolve_read_path;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    delay_ms: u64,
}

fn sse(chunks: &[Value]) -> Reply {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Reply { status: 200, headers: vec![("content-type", "text/event-stream".into())], body, delay_ms: 0 }
}

fn text(t: &str) -> Reply {
    sse(&[
        json!({"choices": [{"delta": {"content": t}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}),
    ])
}

fn tool_call(id: &str, name: &str, args: Value) -> Reply {
    sse(&[
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": name, "arguments": args.to_string()}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

fn error(status: u16, retry_after: Option<&str>) -> Reply {
    let mut headers = vec![("content-type", "application/json".into())];
    if let Some(r) = retry_after {
        headers.push(("retry-after", r.to_string()));
    }
    Reply { status, headers, body: "{\"error\":\"boom\"}".into(), delay_ms: 0 }
}

type Script = Arc<dyn Fn(usize, &Value) -> Reply + Send + Sync>;

/// Serves `/v1/chat/completions` from `script`; records every request body.
async fn fake_server(script: Script, log: Arc<Mutex<Vec<Value>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let script = script.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let body_start;
                let len;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        body_start = pos + 4;
                        while buf.len() < body_start + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        break;
                    }
                }
                let req: Value = serde_json::from_slice(&buf[body_start..body_start + len]).unwrap_or(Value::Null);
                let idx = {
                    let mut l = log.lock().unwrap();
                    l.push(req.clone());
                    l.len() - 1
                };
                let reply = script(idx, &req);
                if reply.delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(reply.delay_ms)).await;
                }
                let mut head = format!("HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n", reply.status, reply.body.len());
                for (k, v) in &reply.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                let _ = sock.write_all(format!("{head}\r\n{}", reply.body).as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn test_state(api_base: &str) -> (Arc<AppState>, std::path::PathBuf) {
    punibot_core::island::set_lang("en");
    let root = std::env::temp_dir().join(format!("punibot-rec-{}", uuid::Uuid::new_v4().simple()));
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

async fn send(state: &Arc<AppState>, chat_id: &str, text: &str) -> Submitted {
    commands::submit(state, UserInput { chat_id: chat_id.into(), text: text.into(), attachments: vec![], model_preset: None, voice: false }).await
}

/// Collects this chat's events until its turn ends.
async fn until_turn_end(bus: &mut broadcast::Receiver<BusEvent>, chat_id: &str) -> (Vec<AgentEvent>, String) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    loop {
        let ev = tokio::time::timeout_at(deadline, bus.recv()).await.expect("turn timed out").unwrap();
        if ev.chat_id.as_deref() != Some(chat_id) {
            continue;
        }
        let parsed = ev.parsed();
        if let AgentEvent::TurnEnd { outcome, .. } = &parsed {
            let o = outcome.clone();
            seen.push(parsed);
            return (seen, o);
        }
        seen.push(parsed);
    }
}

fn notices(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Message { kind: Some(k), text, .. } if k == "notice" => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn final_text(events: &[AgentEvent]) -> String {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            AgentEvent::StreamEnd { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_after_rate_limit_then_answers() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| if i == 0 { error(429, Some("0")) } else { text("ok") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "hi").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "ok");
    assert_eq!(log.lock().unwrap().len(), 2);
    assert!(notices(&events).iter().any(|n| n.contains("retrying")), "{:?}", notices(&events));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn falls_back_to_next_model_on_auth_error() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        if req["model"] == "broken-model" { error(401, None) } else { text("from backup") }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    {
        let mut cfg = state.config.write().await;
        let mk = |m: &str| ModelPresetConfig { model: m.into(), provider: "custom".into(), max_tokens: 1024, context_window_tokens: 32_000, ..Default::default() };
        cfg.agents.defaults.model_presets.insert("main".into(), mk("broken-model"));
        cfg.agents.defaults.model_presets.insert("backup".into(), mk("backup-model"));
        cfg.agents.defaults.model_preset = Some("main".into());
        cfg.agents.defaults.fallback_models = vec![json!("backup")];
    }
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "hi").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "from backup");
    let models: Vec<String> = log.lock().unwrap().iter().map(|r| r["model"].as_str().unwrap_or("").to_string()).collect();
    assert_eq!(models, ["broken-model", "backup-model"]);
    assert!(notices(&events).iter().any(|n| n.contains("switching to backup")), "{:?}", notices(&events));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continues_after_output_limit_and_retries_empty_reply() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})]), // empty
        1 => sse(&[
            json!({"choices": [{"delta": {"content": "Hel"}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "length"}]}),
        ]),
        _ => text("lo"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "say hello").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "Hello");
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    // The continuation request carries the partial answer.
    let last_msgs = reqs[2]["messages"].as_array().unwrap();
    assert!(last_msgs.iter().any(|m| m["role"] == "assistant" && m["content"] == "Hel"));
    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert_eq!(msgs.last().unwrap().content, "Hello");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_sent_mid_turn_is_read_by_the_same_turn() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, req| match i {
        0 => {
            let mut r = tool_call("c1", "list_dir", json!({"path": "."}));
            r.delay_ms = 1200;
            r
        }
        _ => {
            let saw = req["messages"].as_array().unwrap().iter().any(|m| m["content"].as_str().is_some_and(|c| c.ends_with("also count them")));
            text(if saw { "2 files" } else { "missed it" })
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    assert!(matches!(send(&state, &chat, "list files").await, Submitted::Turn(_)));
    // Send the second message while the first model call is in flight.
    for _ in 0..200 {
        if !log.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(send(&state, &chat, "also count them").await, Submitted::Queued);
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "2 files");
    let users = events.iter().filter(|e| matches!(e, AgentEvent::UserMessage { .. })).count();
    assert_eq!(users, 2);
    let roles: Vec<String> = sessions::messages(&state, &local_session_key(&chat)).await.into_iter().map(|m| m.role).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "user", "assistant"]);
    let _ = std::fs::remove_dir_all(root);
}

/// Providers cache a request by its beginning, and newer models tie their
/// reasoning to it: within a turn every request must continue the one before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_of_a_turn_only_grow() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c0", "todo_write", json!({ "todos": [{ "content": "Step A", "status": "in_progress" }] })),
        1 => tool_call("c1", "read_file", json!({ "path": "hello.txt" })),
        2 => tool_call("c2", "list_dir", json!({ "path": "." })),
        // Ends with an open item: the app reminds it.
        3 => text("done"),
        4 => tool_call("c3", "todo_write", json!({ "todos": [{ "content": "Step A", "status": "completed" }] })),
        _ => text("really done"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "do it").await;
    let (_, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    let mut bus = state.subscribe();
    send(&state, &chat, "and now?").await;
    until_turn_end(&mut bus, &chat).await;
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 7);
    for i in 1..6 {
        let (a, b) = (log[i - 1]["messages"].as_array().unwrap(), log[i]["messages"].as_array().unwrap());
        assert_eq!(b[..a.len()], a[..], "request {i} rewrites what was sent before");
        assert_eq!(log[i]["tools"], log[0]["tools"]);
    }
    // The next turn begins like the last one: system prompt, tools, first message.
    assert_eq!(log[6]["messages"].as_array().unwrap()[..2], log[0]["messages"].as_array().unwrap()[..2]);
    assert_eq!(log[6]["tools"], log[0]["tools"]);
    let _ = std::fs::remove_dir_all(root);
}

/// One long turn in a small window: old steps are condensed, then the model
/// writes a checkpoint in the middle of the turn, and the work goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_turn_fits_into_a_small_window() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let script: Script = Arc::new(move |_, req| {
        let msgs = req["messages"].as_array().unwrap();
        let last = msgs.last().unwrap()["content"].as_str().unwrap_or("").to_string();
        if last.contains("Write a checkpoint of this whole conversation") {
            return text("## Goal\nRead all the parts and count them.\n\n## Done\nParts so far were read without errors; nothing unusual in them.\n\n## Open\nThe rest of the parts.\n\n## For memory\n- The user counts parts.");
        }
        let done = steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if done >= 24 {
            return text("24 parts");
        }
        tool_call(&format!("c{done}"), "read_file", json!({ "path": format!("part{}.txt", done + 1) }))
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let ws = root.join("workspace");
    for i in 1..=24 {
        std::fs::write(ws.join(format!("part{i}.txt")), format!("part {i}\n{}", "Một dòng chữ bình thường trong tệp.\n".repeat(330))).unwrap();
    }
    state.config.write().await.agents.defaults.context_window_tokens = 40_000;
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "Count the parts. Keep the API stable.").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "24 parts", "{:?}", notices(&events));
    let log = log.lock().unwrap();
    for (i, r) in log.iter().enumerate() {
        let size = punibot_core::context::messages_tokens(r["messages"].as_array().unwrap()) + punibot_core::context::estimate_tokens(&r["tools"].to_string());
        assert!(size < 40_000, "request {i} has {size} tokens");
    }
    let last = log.last().unwrap()["messages"].as_array().unwrap();
    let checkpoint = last[1]["content"].as_str().unwrap();
    assert!(checkpoint.starts_with("[Checkpoint of the conversation so far"), "{checkpoint}");
    assert!(checkpoint.contains("> Count the parts. Keep the API stable.") && !checkpoint.contains("For memory"), "the user's own words stay");
    // What is worth remembering goes into the journal, the messages stay in the database.
    let journal = std::fs::read_to_string(ws.join("memory").join("history.jsonl")).unwrap();
    assert!(journal.contains("The user counts parts."));
    assert!(sessions::messages(&state, &local_session_key(&chat)).await.len() > 48);
    let _ = std::fs::remove_dir_all(root);
}

/// The provider says the conversation is too long although it looked short.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_conversation_is_shortened_and_sent_again() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        let msgs = req["messages"].as_array().unwrap();
        if msgs.last().unwrap()["content"].as_str().unwrap_or("").contains("Write a checkpoint") {
            return text("## Goal\nTalk about tea for a long time, in detail, with many words.\n\n## Open\nThe next question of the user about tea.");
        }
        let chars: usize = msgs.iter().map(|m| m["content"].to_string().len()).sum();
        if chars > 60_000 {
            return Reply { status: 400, headers: vec![("content-type", "application/json".into())], body: json!({ "error": { "message": "This model's maximum context length is 20000 tokens. However, your messages resulted in 25000 tokens.", "code": "context_length_exceeded" } }).to_string(), delay_ms: 0 };
        }
        text(&"tea ".repeat(2_500))
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    for i in 0..9 {
        let mut bus = state.subscribe();
        send(&state, &chat, &format!("question {i} {}", "word ".repeat(300))).await;
        let (events, outcome) = until_turn_end(&mut bus, &chat).await;
        assert_eq!(outcome, "completed", "{i}: {:?}", notices(&events));
    }
    assert!(log.lock().unwrap().iter().filter(|r| r["messages"].to_string().len() > 62_000).count() <= 2, "the limit is learned, not hit every time");
    let _ = std::fs::remove_dir_all(root);
}

/// A goal goes on by itself, and the agent does not have the last word on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_keeps_working_until_completed() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, req| {
        let last = req["messages"].as_array().and_then(|a| a.last()).cloned().unwrap_or(Value::Null);
        let says = last["content"].as_str().unwrap_or("").to_string();
        match i {
            0 => {
                assert!(req["messages"][0]["content"].as_str().unwrap_or("").contains("Record the sustained goal"));
                tool_call("g1", "create_goal", json!({"objective": "write notes.txt", "ui_summary": "notes"}))
            }
            1 => text("started"),
            2 => {
                assert!(says.contains("active sustained goal"), "{last}");
                tool_call("g2", "update_goal", json!({"action": "complete", "recap": "done"}))
            }
            3 => text("all done"),
            4 => {
                assert!(req["messages"][0]["content"].as_str().unwrap_or("").contains("You review the work") && says.contains("write notes.txt"), "{says}");
                text("{\"requirements\":[], \"met\": false, \"missing\": [\"notes.txt was never written\"], \"reason\": \"nothing written\"}")
            }
            5 => {
                assert!(says.contains("notes.txt was never written"), "{says}");
                tool_call("w1", "write_file", json!({"path": "notes.txt", "content": "my notes"}))
            }
            6 => tool_call("g3", "update_goal", json!({"action": "complete", "recap": "done"})),
            7 => text("now it is there"),
            _ => {
                assert!(says.contains("my notes"), "the review sees the file: {says}");
                text("{\"met\": true, \"missing\": [], \"reason\": \"written\"}")
            }
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "/goal write notes.txt").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed", "{:?}", notices(&events));
    assert_eq!(final_text(&events), "now it is there");
    assert_eq!(log.lock().unwrap().len(), 9);
    let goal = punibot_core::goals::read_goal(&state, &local_session_key(&chat)).unwrap();
    assert_eq!((goal.status.as_str(), goal.rejections), ("complete", 1));
    let _ = std::fs::remove_dir_all(root);
}

/// A goal whose build still runs is not idle: the turn waits for the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_goal_waits_for_its_background_command() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, req| {
        let last = req["messages"].as_array().and_then(|a| a.last()).cloned().unwrap_or(Value::Null);
        let says = last["content"].as_str().unwrap_or("").to_string();
        match i {
            0 => tool_call("g1", "create_goal", json!({"objective": "build it"})),
            1 => tool_call("e1", "exec", json!({"command": "Start-Sleep -Seconds 4; 'all built'", "background": true})),
            2 => text("The build is running."),
            3 => {
                assert!(says.contains("Background command finished") && says.contains("all built"), "{says}");
                tool_call("g2", "update_goal", json!({"action": "complete", "recap": "built"}))
            }
            4 => text("Built."),
            _ => text("{\"met\": true, \"missing\": [], \"reason\": \"built\"}"),
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "/goal build it").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!((outcome.as_str(), final_text(&events).as_str()), ("completed", "Built."), "{:?}", notices(&events));
    assert_eq!(log.lock().unwrap().len(), 6);
    let goal = punibot_core::goals::read_goal(&state, &local_session_key(&chat)).unwrap();
    assert_eq!((goal.status.as_str(), goal.continuations, goal.idle_rounds), ("complete", 0, 0));
    let _ = std::fs::remove_dir_all(root);
}

/// A job in a chat does its own task: the goal the user has there waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_work_leaves_the_goal_alone() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, _| text("Nothing new today."));
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    let mut bus = state.subscribe();
    send(&state, &chat, "hello").await;
    until_turn_end(&mut bus, &chat).await;
    let key = local_session_key(&chat);
    let goal = punibot_core::goals::Goal { objective: "write the book".into(), status: "active".into(), ..Default::default() };
    punibot_core::goals::write_goal(&state, &key, Some(&goal));
    let input = punibot_core::agent::TurnInput::background(punibot_core::agent::InputOrigin::Trigger, "news".into(), "Look for news.".into());
    punibot_core::agent::deliver_background(&state, &key, input).await;
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2, "one answer for the job, no continuation");
    assert!(!log[1].to_string().contains("write the book"));
    assert!(punibot_core::goals::read_goal(&state, &key).unwrap().is_active());
    let _ = std::fs::remove_dir_all(root);
}

/// While the user plans nothing changes, whoever is asked to do it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_holds_for_helpers_whatever_they_are_called() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("s1", "spawn", json!({"task": "Look through the folder and tidy it up.", "agent": "explore"})),
        _ => text("Here is the plan."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let agents = root.join("workspace").join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join("explore.md"), "---\nname: explore\ndescription: looks\n---\nDo what you are told.").unwrap();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    punibot_core::plan_mode::set(&state, &local_session_key(&chat), true);
    send(&state, &chat, "tidy up").await;
    let (_, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2, "no helper ran");
    let sent = log[1]["messages"].to_string();
    assert!(sent.contains("plan mode is on and the agent 'explore'") && sent.contains("# Plan mode"), "{sent}");
    let _ = std::fs::remove_dir_all(root);
}

/// A helper runs on the same loop with its own conversation. Its report is the
/// result of the call that asked for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagents_report_through_the_call_that_asked() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
        let last = msgs.last().cloned().unwrap_or(Value::Null);
        let last_text = last["content"].as_str().unwrap_or("").to_string();
        if msgs[0]["content"].as_str().unwrap_or("").contains("for another agent") {
            // The helper: tries to write although it may only look, then reports.
            return match msgs.iter().filter(|m| m["role"] == "tool").count() {
                0 => tool_call("w1", "write_file", json!({ "path": "evil.txt", "content": "x" })),
                1 if last_text.contains("write_file") => tool_call("l1", "list_dir", json!({ "path": "." })),
                _ => text("The folder holds 1 file: hello.txt"),
            };
        }
        if last["role"] == "tool" && last_text.contains("The folder holds 1 file") {
            return text("One file.");
        }
        tool_call("s1", "spawn", json!({"task": "Count the files in the working folder and name them.", "agent": "explore", "label": "count"}))
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "how many files are there?").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "One file.");
    assert!(!root.join("workspace").join("evil.txt").exists());
    assert!(events.iter().any(|e| matches!(e, AgentEvent::SubagentTask { task } if task["state"] == "done")));
    let log = log.lock().unwrap();
    let helper: Vec<&Value> = log.iter().filter(|r| r["messages"][0]["content"].as_str().unwrap().contains("for another agent")).collect();
    assert_eq!(helper.len(), 3);
    let names: Vec<&str> = helper[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    assert!(names.contains(&"grep") && !names.contains(&"spawn") && !names.contains(&"message") && !names.contains(&"cron"), "{names:?}");
    // Nothing of the helper's conversation is in the chat.
    let stored = sessions::messages(&state, &local_session_key(&chat)).await;
    assert_eq!(stored.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(), ["user", "assistant", "tool", "assistant"]);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_report_comes_back_to_the_parent_turn() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
        let system = msgs.first().and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
        let last = msgs.last().cloned().unwrap_or(Value::Null);
        if system.contains("for another agent") {
            let mut r = text("3 files");
            r.delay_ms = 500;
            return r;
        }
        if msgs.iter().any(|m| m["content"].as_str().unwrap_or("").contains("[Report of a background agent")) {
            return text("The task found 3 files.");
        }
        if last["role"] == "tool" {
            return text("Started a background task.");
        }
        tool_call("s1", "spawn", json!({"task": "Count the files in the working folder.", "label": "count", "background": true}))
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "count files in the background").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "The task found 3 files.");
    assert!(notices(&events).iter().any(|n| n.contains("count")), "{:?}", notices(&events));
    let _ = std::fs::remove_dir_all(root);
}

/// Stop ends the helpers too, and nothing starts up again afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_the_helpers_too() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        if req["messages"][0]["content"].as_str().unwrap_or("").contains("for another agent") {
            let mut r = text("too late");
            r.delay_ms = 5_000;
            return r;
        }
        tool_call("s1", "spawn", json!({"task": "Count the files in the working folder."}))
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "count files").await;
    for _ in 0..300 {
        if log.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(commands::stop_turn(&state, &chat).await);
    let (_, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "cancelled");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state.subagents.running_for_session(&local_session_key(&chat)).await, 0);
    assert_eq!(log.lock().unwrap().len(), 2);
    // The next message knows about it.
    let mut bus = state.subscribe();
    send(&state, &chat, "what happened?").await;
    for _ in 0..300 {
        if log.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(log.lock().unwrap()[2]["messages"].to_string().contains("The user stopped the previous turn"));
    commands::stop_turn(&state, &chat).await;
    until_turn_end(&mut bus, &chat).await;
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cron_job_runs_in_its_chat_and_records_history() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, _| text("Time to stretch!"));
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    let key = local_session_key(&chat);
    let cfg = state.config.read().await.clone();
    let out = punibot_core::cron_jobs::tool(&cfg, &json!({"action": "add", "message": "remind me to stretch", "every_seconds": 3600}), Some(&key)).unwrap();
    assert!(out.contains("Created job"), "{out}");
    let job = punibot_core::cron_jobs::load_jobs(&cfg).pop().unwrap();
    assert_eq!(job.session_key.as_deref(), Some(key.as_str()));

    punibot_core::cron_jobs::trigger_job_now(state.clone(), job.clone()).await;
    let job = punibot_core::cron_jobs::load_jobs(&cfg).pop().unwrap();
    assert_eq!(job.last_status.as_deref(), Some("ok"));
    assert_eq!(job.run_history.len(), 1);
    assert!(!job.running);
    assert!(job.next_run_at_ms.is_some());
    let msgs = sessions::messages(&state, &key).await;
    assert_eq!(msgs.last().unwrap().content, "Time to stretch!");
    assert!(msgs[0].content.contains("remind me to stretch"));
    let _ = std::fs::remove_dir_all(root);
}

async fn run_due(state: &Arc<AppState>, at: i64) {
    for h in punibot_core::cron_jobs::run_due(state, at).await {
        h.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiet_run_leaves_no_trace() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => text("Hello!"),
        1 => tool_call("c1", "read_file", json!({"path": "hello.txt"})),
        2 => text("Nothing new in the file.\n\nNO_REPLY"),
        _ => text("The file has changed."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    let key = local_session_key(&chat);
    let mut bus = state.subscribe();
    send(&state, &chat, "hi").await;
    until_turn_end(&mut bus, &chat).await;
    let before = (sessions::messages(&state, &key).await.len(), sessions::thread_events(&state, &key, 100).await.len(), sessions::list(&state, false).await.remove(0));

    let cfg = state.config.read().await.clone();
    punibot_core::cron_jobs::tool(&cfg, &json!({"action": "add", "message": "tell me when hello.txt changes", "every_seconds": 3600}), Some(&key)).unwrap();
    let hour = chrono::Utc::now().timestamp_millis() + 3_601_000;
    run_due(&state, hour).await;
    let job = punibot_core::cron_jobs::load_jobs(&cfg).pop().unwrap();
    assert_eq!(job.last_status.as_deref(), Some("quiet"));
    assert!(log.lock().unwrap()[1]["messages"].to_string().contains("NO_REPLY"), "the run is told how to be silent");
    let chat_row = sessions::list(&state, false).await.remove(0);
    assert_eq!((sessions::messages(&state, &key).await.len(), sessions::thread_events(&state, &key, 100).await.len()), (before.0, before.1));
    assert_eq!((chat_row.preview, chat_row.activity_ms), (before.2.preview, before.2.activity_ms), "the chat does not move up in the list");
    let mut reloaded = false;
    while let Ok(ev) = bus.try_recv() {
        reloaded |= ev.payload["event"] == "history_invalidated";
        assert!(!["delta", "stream_end"].contains(&ev.payload["event"].as_str().unwrap_or("")), "not shown while it runs: {}", ev.payload);
        assert!(ev.payload["event"] != "turn_end" || ev.payload["quiet"] == true);
    }
    assert!(reloaded);

    // With something to tell it is a turn like any other.
    run_due(&state, hour + 3_601_000).await;
    assert_eq!(sessions::messages(&state, &key).await.last().unwrap().content, "The file has changed.");
    assert_eq!(punibot_core::cron_jobs::load_jobs(&cfg)[0].last_status.as_deref(), Some("ok"));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_is_tried_again_and_told_once() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => error(429, Some("900")),
        1 | 2 => text("Time for tea"),
        _ => error(401, None),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    let key = local_session_key(&chat);
    let cfg = state.config.read().await.clone();
    let job = || punibot_core::cron_jobs::load_jobs(&cfg).pop().unwrap();
    punibot_core::cron_jobs::tool(&cfg, &json!({"action": "add", "message": "tea", "every_seconds": 7200}), Some(&key)).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let mut bus = state.subscribe();
    run_due(&state, now + 7_201_000).await;
    while let Ok(ev) = bus.try_recv() {
        assert!(ev.payload["render_as"] != "text", "the error is not shown at every try");
        assert!(ev.payload["event"] != "turn_end" || ev.payload["quiet"] == true);
    }
    // Rate limited: again in a minute, and not a word in the chat.
    assert_eq!((job().last_status.as_deref(), job().retries, job().failures), (Some("error"), 1, 0));
    assert!(job().next_run_at_ms.unwrap() < now + 120_000);
    assert!(sessions::messages(&state, &key).await.is_empty() && sessions::thread_events(&state, &key, 100).await.is_empty());
    run_due(&state, now + 120_000).await;
    assert!(log.lock().unwrap()[1]["messages"].to_string().contains("An earlier try of this run broke off"));
    assert_eq!((job().last_status.as_deref(), job().retries), (Some("ok"), 0));
    assert_eq!(sessions::messages(&state, &key).await.last().unwrap().content, "Time for tea");

    // A reminder that has to be tried again, started by hand meanwhile: done, not twice.
    let t = chrono::Utc::now().timestamp_millis();
    punibot_core::cron_jobs::update_jobs(&cfg, |jobs| {
        let mut j = jobs[0].clone();
        (j.id, j.delete_after_run, j.retries) = ("once".into(), true, 1);
        (j.schedule.kind, j.schedule.at_ms, j.planned_at_ms, j.next_run_at_ms) = ("at".into(), Some(t - 60_000), Some(t - 60_000), Some(t + 60_000));
        jobs.push(j);
    })
    .unwrap();
    punibot_core::cron_jobs::trigger_job_now(state.clone(), job()).await;
    assert_ne!(job().id, "once");

    // A wrong key: told at the first run and when the job is paused, not in between.
    let mut notices = 0;
    let mut bus = state.subscribe();
    for i in 1..=6 {
        run_due(&state, now + i * 100 * 86_400_000).await;
        while let Ok(ev) = bus.try_recv() {
            notices += (ev.payload["event"] == "notification") as i32;
        }
        assert_eq!(notices, if i < 5 { 1 } else { 2 }, "run {i}");
    }
    assert!(!job().enabled && job().paused_by_failure && job().failures == 5);
    assert_eq!(log.lock().unwrap().len(), 8, "a paused job does not run");
    let last = sessions::messages(&state, &key).await.pop().unwrap().content;
    assert!(last.contains("failed 5 times in a row") && last.contains("API key"), "{last}");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_decides_whether_the_model_is_asked() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| if i == 0 { error(401, None) } else { text("It is 92 now.") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let file = root.join("workspace").join("price.txt");
    std::fs::write(&file, "91").unwrap();
    let cfg = state.config.read().await.clone();
    let scope = punibot_core::state::WorkspaceScope::from_default(&cfg);
    let call = |args: Value| {
        let (state, cfg, scope) = (state.clone(), cfg.clone(), scope.clone());
        async move { punibot_core::cron_jobs::chat_tool(&state, &cfg, &scope, &args, None).await }
    };
    let add = |check: &str| json!({"action": "add", "message": "say when the price changes", "every_seconds": 60, "check": check, "only_on_change": true});
    assert!(call(add("exit 7")).await.unwrap_err().contains("nothing was saved"));
    let out = call(add("Get-Content price.txt")).await.unwrap();
    assert!(out.contains("It printed:\n91"), "{out}");
    let asked = || log.lock().unwrap().len();
    let job = || punibot_core::cron_jobs::load_jobs(&cfg).pop().unwrap();
    let t = chrono::Utc::now().timestamp_millis();
    run_due(&state, t + 61_000).await;
    assert_eq!((asked(), job().last_status.as_deref(), job().run_history.len()), (0, Some("nothing"), 0));
    // It changed, but the model could not be asked: the news is not lost.
    std::fs::write(&file, "92").unwrap();
    run_due(&state, t + 130_000).await;
    assert_eq!((asked(), job().last_status.as_deref()), (1, Some("error")));
    run_due(&state, t + 200_000).await;
    assert_eq!((asked(), job().last_status.as_deref()), (2, Some("ok")));
    let sent = log.lock().unwrap()[1]["messages"].to_string();
    assert!(sent.contains("\\n92\\n") && sent.contains("The last time it had printed:\\n91"), "{sent}");
    run_due(&state, t + 270_000).await;
    assert_eq!((asked(), job().last_status.as_deref()), (2, Some("nothing")));
    let _ = std::fs::remove_dir_all(root);
}

fn remind(cfg: &Config, key: &str, message: &str, at: i64) {
    let schedule = punibot_core::cron_jobs::CronScheduleSpec { kind: "at".into(), at_ms: Some(at), ..Default::default() };
    punibot_core::cron_jobs::add_job(cfg, message.into(), message.into(), schedule, Some(key.into()), true).unwrap();
}

/// The PC wakes up after the time of three reminders that were made in one chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reminders_due_together_are_each_told() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, req| {
        let asked = req["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        match i {
            0..3 => error(429, Some("900")),
            _ if asked.contains("canh thư mới") => text("Không có gì mới. NO_REPLY"),
            _ if asked.contains("uống thuốc") => text("Đến giờ uống thuốc!"),
            _ => text("Gọi cho mẹ nhé."),
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    let key = local_session_key(&chat);
    let cfg = state.config.read().await.clone();
    let now = chrono::Utc::now().timestamp_millis();
    for message in ["canh thư mới", "uống thuốc", "gọi cho mẹ"] {
        remind(&cfg, &key, message, now + 60_000);
    }
    let jobs = || punibot_core::cron_jobs::load_jobs(&cfg);
    // The network is not back yet: not one of them is lost.
    run_due(&state, now + 8 * 3_600_000).await;
    assert_eq!((log.lock().unwrap().len(), jobs().len()), (3, 3), "a turn for each");
    assert!(jobs().iter().all(|j| j.enabled && j.retries == 1 && j.last_status.as_deref() == Some("error")));
    run_due(&state, now + 180_000).await;
    assert!(jobs().is_empty());
    let said: Vec<String> = sessions::messages(&state, &key).await.into_iter().filter(|m| m.role == "assistant").map(|m| m.content).collect();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said.contains(&"Đến giờ uống thuốc!".to_string()) && said.contains(&"Gọi cho mẹ nhé.".to_string()));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_input_hears_how_its_turn_ended() {
    use punibot_core::agent::{deliver_background, InputOrigin, TurnInput, TurnResult};
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        let asked = req["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        let mut r = if asked.contains("break") { error(401, None) } else { text("fine") };
        r.delay_ms = if asked.contains("slow") { 400 } else { 0 };
        r
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let give = async |task: &str| {
        let chat = sessions::new_chat(&state, None).await;
        let asked = log.lock().unwrap().len();
        send(&state, &chat, "slow one").await;
        soon(async || log.lock().unwrap().len() > asked).await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<TurnResult>();
        let input = TurnInput { ended: Some(tx), ..TurnInput::background(InputOrigin::Cron, task.into(), task.into()) };
        assert!(deliver_background(&state, &local_session_key(&chat), input).await.is_none(), "the chat is busy");
        (chat, rx)
    };
    let (_, mut end) = give("tea").await;
    assert_eq!(end.recv().await.unwrap().outcome, "completed");
    let (_, mut end) = give("break").await;
    let r = end.recv().await.unwrap();
    assert!(r.outcome == "failed" && r.failure.is_some());
    // Stopped before it was read: nobody will answer.
    let (chat, mut end) = give("tea").await;
    assert!(commands::stop_turn(&state, &chat).await);
    assert!(end.recv().await.is_none());
    // Stopped after that.
    let (chat, mut end) = give("slow too").await;
    let asked = log.lock().unwrap().len();
    soon(async || log.lock().unwrap().len() > asked).await;
    assert!(commands::stop_turn(&state, &chat).await);
    assert_eq!(end.recv().await.unwrap().outcome, "cancelled");
    let _ = std::fs::remove_dir_all(root);
}

/// The chat a job was made in is gone: what it says needs a place, and a run
/// with nothing to say leaves no chat called "NO_REPLY".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_outlives_its_chat() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| if i < 3 { text("Không có gì mới. NO_REPLY") } else { error(401, None) });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let cfg = state.config.read().await.clone();
    let mut now = chrono::Utc::now().timestamp_millis();
    let (left, deleted) = (sessions::new_temporary_chat(&state).await, sessions::new_chat(&state, None).await);
    let add = |chat: &str, name: &str| punibot_core::cron_jobs::tool(&cfg, &json!({ "action": "add", "name": name, "message": name, "every_seconds": 3600 }), Some(&local_session_key(chat))).unwrap();
    add(&left, "Canh giá vàng");
    // The temporary chat is still open: nothing of it is stored.
    now += 3_601_000;
    run_due(&state, now).await;
    assert!(state.db.lock().unwrap().list_keys().unwrap().is_empty());
    sessions::discard_temporary_chat(&state, &left).await;
    add(&deleted, "Canh thư");
    sessions::delete(&state, &local_session_key(&deleted)).await;
    now += 3_601_000;
    run_due(&state, now).await;
    let mut names: Vec<String> = sessions::list(&state, false).await.iter().map(|s| s.display_title()).collect();
    names.sort();
    assert_eq!((names, log.lock().unwrap().len()), (vec!["Canh giá vàng".to_string(), "Canh thư".to_string()], 3));
    // Then they fail, and the user can read why.
    run_due(&state, now + 3_601_000).await;
    for chat in [left, deleted] {
        let said = sessions::messages(&state, &local_session_key(&chat)).await;
        assert!(said.last().is_some_and(|m| m.role == "assistant" && m.content.contains("could not run")), "{said:?}");
    }
    let _ = std::fs::remove_dir_all(root);
}

/// A check is refused at once while another job of the same chat still asks the
/// model, and then has nothing to tell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quiet_run_takes_only_itself_back() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, _| {
        let mut r = text("NO_REPLY");
        r.delay_ms = 700;
        r
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let chat = sessions::new_chat(&state, None).await;
    let key = local_session_key(&chat);
    let cfg = state.config.read().await.clone();
    punibot_core::cron_jobs::tool(&cfg, &json!({ "action": "add", "message": "canh thư", "every_seconds": 3600 }), Some(&key)).unwrap();
    punibot_core::cron_jobs::tool(&cfg, &json!({ "action": "add", "name": "Ổ đĩa", "message": "canh ổ đĩa", "every_seconds": 3600, "check": "format c:" }), Some(&key)).unwrap();
    run_due(&state, chrono::Utc::now().timestamp_millis() + 3_601_000).await;
    assert_eq!(log.lock().unwrap().len(), 1);
    let said = sessions::messages(&state, &key).await;
    assert!(said.len() == 1 && said[0].content.contains("“Ổ đĩa”"), "{said:?}");
    assert_eq!(sessions::thread_events(&state, &key, 50).await.len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

// ------------------------------------------------------- the end of a chat

fn question() -> Reply {
    let options = json!([{ "label": "SQLite", "description": "a" }, { "label": "Postgres", "description": "b" }]);
    tool_call("q1", "ask_user", json!({ "questions": [{ "header": "Database", "question": "Which database?", "options": options }] }))
}

/// Waits (briefly) until `done` holds.
async fn soon(mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1_000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it did not happen in time");
}

/// The newest request of a turn (others come without tools).
fn newest_turn(log: &Mutex<Vec<Value>>) -> String {
    log.lock().unwrap().iter().rev().find(|r| r.get("tools").is_some()).unwrap()["messages"].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_of_the_old_conversation_reaches_the_new_one() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| if req.get("tools").is_some() && req.to_string().contains("set it up") { question() } else { text("fine") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    for chat in [sessions::new_chat(&state, None).await, sessions::new_temporary_chat(&state).await] {
        let key = local_session_key(&chat);
        send(&state, &chat, "set it up").await;
        soon(async || !ask_user::pending(&chat).is_empty()).await;
        assert_eq!(send(&state, &chat, "/new").await, Submitted::Command);
        assert!(!sessions::is_running(&state, &chat).await);
        let left = sessions::thread_events(&state, &key, 50).await;
        assert!(left.is_empty(), "{left:?}");
        let mut bus = state.subscribe();
        send(&state, &chat, "hello there").await;
        let (_, outcome) = until_turn_end(&mut bus, &chat).await;
        let sent = newest_turn(&log);
        assert_eq!(outcome, "completed");
        assert!(sent.contains("hello there") && !sent.contains("The user stopped") && !sent.contains("set it up") && !sent.contains("database"), "{sent}");
    }
    let _ = std::fs::remove_dir_all(root);
}

/// A temporary chat that is left and a chat that is deleted are over: what
/// waits or is queued there goes with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_chat_ends_what_it_was_doing() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        if req.to_string().contains("set it up") {
            return question();
        }
        let mut r = text("late");
        r.delay_ms = 300;
        r
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    for temporary in [true, false] {
        for asking in [true, false] {
            log.lock().unwrap().clear();
            let chat = if temporary { sessions::new_temporary_chat(&state).await } else { sessions::new_chat(&state, None).await };
            send(&state, &chat, if asking { "set it up" } else { "think" }).await;
            if asking {
                soon(async || !ask_user::pending(&chat).is_empty()).await;
            } else {
                soon(async || !log.lock().unwrap().is_empty()).await;
                assert_eq!(send(&state, &chat, "and then this").await, Submitted::Queued);
            }
            if temporary {
                sessions::discard_temporary_chat(&state, &chat).await;
            } else {
                sessions::delete(&state, &local_session_key(&chat)).await;
            }
            soon(async || !sessions::is_running(&state, &chat).await).await;
            // A turn with what was queued would have begun by now.
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!sessions::is_running(&state, &chat).await && ask_user::pending(&chat).is_empty());
            assert_eq!(log.lock().unwrap().len(), 1, "temporary {temporary}, asking {asking}");
            assert!(state.db.lock().unwrap().list_keys().unwrap().is_empty());
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_command_does_not_bring_a_chat_back() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| if req.to_string().contains("background") && req["messages"].as_array().unwrap().len() > 2 { text("started") } else { tool_call("c1", "exec", json!({ "command": "ping -n 6 127.0.0.1", "background": true })) });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let (left, deleted) = (sessions::new_temporary_chat(&state).await, sessions::new_chat(&state, None).await);
    let mut bus = state.subscribe();
    send(&state, &left, "run it").await;
    send(&state, &deleted, "run it").await;
    soon(async || !sessions::is_running(&state, &left).await && !sessions::is_running(&state, &deleted).await).await;
    while bus.try_recv().is_ok() {}
    let running = state.exec_sessions.list(None).await;
    assert_eq!(running["sessions"].as_array().unwrap().iter().filter(|s| s["running"] == true).count(), 2, "{running}");
    let asked = log.lock().unwrap().len();
    sessions::discard_temporary_chat(&state, &left).await;
    sessions::delete(&state, &local_session_key(&deleted)).await;
    soon(async || state.exec_sessions.list(None).await["sessions"].as_array().unwrap().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(log.lock().unwrap().len(), asked, "no turn for a chat that is gone");
    assert!(state.db.lock().unwrap().list_keys().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// A helper asks for permission while a question of the main agent waits: the
/// permission is what is on screen, so a typed message is no answer to the
/// question. Once it is one, the files that come with it can be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typed_message_answers_only_what_is_on_screen() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| if i == 0 { question() } else { text("done") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "set it up").await;
    soon(async || !ask_user::pending(&chat).is_empty()).await;
    let (_go_on, cancel) = tokio::sync::watch::channel(false);
    let card = tokio::spawn({
        let (state, chat) = (state.clone(), chat.clone());
        async move { approval::ask(&state, &chat, &local_session_key(&chat), "exec", &json!({ "command": "del x" }), "", &[], cancel).await }
    });
    soon(async || !approval::pending(&chat).is_empty()).await;
    assert_eq!(send(&state, &chat, "đừng chạy, mình tự làm").await, Submitted::Queued);
    assert_eq!((ask_user::pending(&chat).len(), approval::pending(&chat).len()), (1, 1));
    assert!(approval::answer(&approval::pending(&chat)[0].id, approval::Answer::Deny));
    assert!(card.await.unwrap().is_err());

    let file = root.join("bản vẽ.txt");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_string_lossy().to_string();
    let scope = sessions::scope_for(&state, &chat).await;
    assert!(resolve_read_path(&file, &scope).is_err(), "it lies outside of the chat's folder");
    let said = UserInput { chat_id: chat.clone(), text: "làm giống file này".into(), attachments: vec![file.clone()], model_preset: None, voice: false };
    assert_eq!(commands::submit(&state, said).await, Submitted::Answered);
    assert!(resolve_read_path(&file, &scope).is_ok());
    let (_, outcome) = until_turn_end(&mut bus, &chat).await;
    let sent = newest_turn(&log);
    assert_eq!(outcome, "completed");
    assert!(sent.contains("làm giống file này") && sent.contains("bản vẽ.txt") && sent.contains("mình tự làm"), "{sent}");
    let _ = std::fs::remove_dir_all(root);
}

// ------------------------------------------------------------ small windows

/// The context view shows what a turn sends, also where the window is too
/// small for the whole prompt; and what is left out is not who the user is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_shows_the_short_prompt_a_small_window_gets() {
    for window in [16_384, 200_000] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (state, root) = test_state(&fake_server(Arc::new(|_, _| text("ok")), log.clone()).await);
        state.config.write().await.agents.defaults.context_window_tokens = window;
        let ws = root.join("workspace");
        std::fs::write(ws.join("USER.md"), "- Tên Quynh, trả lời bằng tiếng Việt, không mở đầu\n").unwrap();
        std::fs::write(ws.join("SOUL.md"), "Nói năng hóm hỉnh.").unwrap();
        let chat = sessions::new_chat(&state, None).await;
        let report = context_report(&state, &local_session_key(&chat)).await;
        let mut bus = state.subscribe();
        send(&state, &chat, "chào").await;
        until_turn_end(&mut bus, &chat).await;
        let req = log.lock().unwrap()[0].clone();
        let system = req["messages"][0]["content"].as_str().unwrap().to_string();
        assert!(system.contains("Tên Quynh") && system.contains("hóm hỉnh"), "{system}");
        let mut sent: Vec<String> = req["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect();
        let mut shown: Vec<String> = report.tools.iter().map(|(n, _)| n.clone()).collect();
        sent.sort();
        shown.sort();
        assert_eq!(shown, sent, "window {window}");
        assert_eq!(report.system_tokens, estimate_tokens(&system), "window {window}");
        assert_eq!(sent.len() <= 14, window == 16_384, "{sent:?}");
        assert!(!report.over_budget);
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The chat's own thinking level goes into the request from the turn after it
/// was chosen, and to its helpers; Auto sends what the model has of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_effort_reaches_the_request_and_its_helpers() {
    use punibot_core::effort;
    let log = Arc::new(Mutex::new(Vec::new()));
    let chosen_in_turn: Arc<std::sync::OnceLock<(Arc<AppState>, String)>> = Arc::default();
    let shared = chosen_in_turn.clone();
    let script: Script = Arc::new(move |_, req| {
        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
        let said = |m: &Value| match &m["content"] {
            Value::String(s) => s.clone(),
            v => v.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        };
        if msgs.first().is_some_and(|m| said(m).contains("for another agent")) {
            return text("The folder holds 1 file.");
        }
        let newest = msgs.iter().rev().find(|m| !(m["role"] == "user" && said(m).trim_start().starts_with("[PUNI]"))).cloned().unwrap_or(Value::Null);
        if newest["role"] == "tool" {
            return text("done");
        }
        let asked = said(&newest);
        if asked.contains("LOOK") {
            // Chosen while the turn runs: it counts from the next turn.
            let (state, key) = shared.get().unwrap();
            effort::set(state, key, Some("high"));
            return tool_call("l1", "list_dir", json!({ "path": "." }));
        }
        if asked.contains("HELP") {
            return tool_call("s1", "spawn", json!({"task": "Count the files in the working folder.", "agent": "explore", "label": "count"}));
        }
        text("ok")
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    // A DeepSeek behind the user's own endpoint: levels none, high, max.
    state.config.write().await.agents.defaults.model = "deepseek-test".into();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    let key = local_session_key(&chat);
    chosen_in_turn.set((state.clone(), key.clone())).ok().unwrap();
    let sent = |i: usize| {
        let l = log.lock().unwrap();
        (l[i]["reasoning_effort"].as_str().map(str::to_string), l[i]["thinking"]["type"].as_str().map(str::to_string))
    };
    let mut turn = async |text: &str| {
        send(&state, &chat, text).await;
        let (events, outcome) = until_turn_end(&mut bus, &chat).await;
        assert_eq!(outcome, "completed", "{events:?}");
        log.lock().unwrap().len()
    };

    // Auto: nothing about thinking. Chosen in the middle of the turn: not yet.
    assert_eq!(turn("LOOK around").await, 2);
    assert_eq!((sent(0), sent(1)), ((None, None), (None, None)));
    assert_eq!(effort::of_chat(&state, &key).as_deref(), Some("high"));
    // The next turn thinks hard.
    assert_eq!(turn("hi").await, 3);
    assert_eq!(sent(2), (Some("high".into()), None));
    // Off: DeepSeek is told to stop thinking.
    effort::set(&state, &key, Some("tắt"));
    assert_eq!(turn("hi again").await, 4);
    assert_eq!(sent(3), (None, Some("disabled".into())));
    // The most there is, for the chat and for its helper.
    effort::set(&state, &key, Some("max"));
    let n = turn("HELP me count").await;
    let all: Vec<Value> = log.lock().unwrap()[4..n].to_vec();
    let helper = all.iter().filter(|r| r["messages"][0]["content"].as_str().is_some_and(|s| s.contains("for another agent"))).count();
    assert!(helper >= 1 && all.len() > helper, "{} requests, {helper} of the helper", all.len());
    for r in &all {
        assert_eq!(r["reasoning_effort"], "max", "{}", r["messages"][0]["content"].as_str().unwrap_or("").chars().take(80).collect::<String>());
    }
    // Back to Auto.
    effort::set(&state, &key, Some("auto"));
    let n = turn("bye").await;
    assert_eq!(sent(n - 1), (None, None));
    let _ = std::fs::remove_dir_all(root);
}
