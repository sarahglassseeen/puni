//! Coding helpers in the agent loop, against a scripted fake OpenAI server:
//! the verify gate, the loop guard, the task list, custom slash commands and
//! project instructions.

use punibot_core::commands::{self, Submitted, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent, BusEvent};
use punibot_core::sessions;
use punibot_core::state::AppState;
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
    // Checkpoints, user commands and tokens go to a scratch data folder, never ~/.punibot.
    static HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        let h = std::env::temp_dir().join(format!("punibot-coding-home-{}", std::process::id()));
        std::fs::create_dir_all(&h).unwrap();
        std::env::set_var("PUNIBOT_HOME", &h);
        h
    });
    assert_eq!(std::env::var("PUNIBOT_HOME").ok().as_deref(), home.to_str());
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


fn last_user(req: &Value) -> String {
    req["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").map(|m| m["content"].to_string()).unwrap_or_default()
}

fn system(req: &Value) -> String {
    req["messages"][0]["content"].as_str().unwrap_or("").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_gate_sends_failures_back_for_a_fix() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "write_file", json!({ "path": "a.txt", "content": "x" })),
        1 => text("done"),
        2 => tool_call("c2", "write_file", json!({ "path": "ok.txt", "content": "fixed" })),
        _ => text("fixed it"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    state.config.write().await.tools.coding.verify_command =
        "if (Test-Path ok.txt) { 'all good' } else { Write-Output 'error: ok.txt is missing'; exit 1 }".into();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "make the check pass").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "fixed it");
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 4, "a fix round follows the failed check");
    let fix = last_user(&log[2]);
    assert!(fix.contains("[PUNI] After your edits the project check") && fix.contains("ok.txt is missing"), "{fix}");
    let verify_steps: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Message { kind: Some(k), tool_events, .. } if k == "tool_hint" && tool_events.first().is_some_and(|t| t.name == "verify") => Some(tool_events[0].status.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(verify_steps, ["running", "error", "running", "done"]);
    let _ = std::fs::remove_dir_all(root);
}

/// "All tests pass" is only believed when tests ran after the last change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_without_a_run_is_questioned_once() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "write_file", json!({ "path": "a.txt", "content": "x" })),
        1 => text("Done, all tests pass."),
        _ => text("I did not run any tests."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "change a.txt").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!((outcome.as_str(), final_text(&events).as_str()), ("completed", "I did not run any tests."));
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 3);
    assert!(last_user(&log[2]).contains("[PUNI]") && last_user(&log[2]).contains("test"), "{}", last_user(&log[2]));
    let _ = std::fs::remove_dir_all(root);
}

/// Who has it tried by a helper, or in a browser, has tried it: no command of
/// the shell is needed for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_without_the_shell_is_believed() {
    const SAID: &str = "Đã test trên trình duyệt: đăng nhập chạy thành công.";
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, req| {
        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
        if msgs[0]["content"].as_str().unwrap_or("").contains("for another agent") {
            return text("The page opens and the sign-in works.");
        }
        match msgs.iter().filter(|m| m["role"] == "tool").count() {
            0 => tool_call("c1", "write_file", json!({ "path": "a.txt", "content": "x" })),
            1 => tool_call("c2", "spawn", json!({ "task": "Open the page in the browser and try to sign in.", "agent": "explore" })),
            _ => text(SAID),
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "change a.txt and try the page").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!((outcome.as_str(), final_text(&events).as_str()), ("completed", SAID));
    assert!(log.lock().unwrap().iter().all(|r| !r.to_string().contains("Your answer says")));
    let _ = std::fs::remove_dir_all(root);
}

/// After larger work the request is gone through once more. "OK" is not shown:
/// the answer given before stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn larger_work_is_looked_over_before_it_ends() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0..=5 => tool_call(&format!("c{i}"), "write_file", json!({ "path": format!("f{i}.txt"), "content": "x" })),
        6 => text("Six files are written."),
        _ => text("OK"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "write f0 to f5").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!((outcome.as_str(), final_text(&events).as_str()), ("completed", "Six files are written."));
    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 8);
        assert!(last_user(&log[7]).contains("write f0 to f5") && last_user(&log[7]).contains("single word OK"));
    }
    let stored = state.db.lock().unwrap().get_messages(&local_session_key(&chat)).unwrap();
    assert!(stored.last().unwrap().content.contains("Six files"), "{:?}", stored.last());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn going_in_circles_is_noticed_and_ended() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| if i < 8 { tool_call(&format!("c{i}"), "list_dir", json!({ "path": "." })) } else { text("I am stuck") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "read it").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "I am stuck");
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 9);
    assert!(!last_user(&log[2]).contains("same result"), "twice can have a reason");
    assert!(last_user(&log[3]).contains("3 times and got the same result"), "{}", last_user(&log[3]));
    assert_eq!(log[8]["tool_choice"], "none", "the last call may not use tools");
    assert_eq!(log[8]["tools"], log[0]["tools"], "but they stay in the request, for the cache");
    assert!(notices(&events).iter().any(|n| n.contains("going in circles")), "{:?}", notices(&events));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_list_is_published_and_open_items_get_one_reminder() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "todo_write", json!({ "todos": [{ "content": "Step A", "status": "in_progress" }, { "content": "Step B", "status": "pending" }] })),
        1 => text("done"),
        2 => tool_call("c2", "todo_write", json!({ "todos": [{ "content": "Step A", "status": "completed" }, { "content": "Step B", "status": "completed" }] })),
        _ => text("all done"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "do A and B").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(final_text(&events), "all done");
    let lists: Vec<usize> = events.iter().filter_map(|e| if let AgentEvent::Todos { todos } = e { Some(todos.len()) } else { None }).collect();
    assert_eq!(lists, [2, 2]);
    let log = log.lock().unwrap();
    assert!(last_user(&log[2]).contains("[PUNI] Your task list") && last_user(&log[2]).contains("Step B"));
    assert_eq!(log.len(), 4);
    let stored = punibot_core::coding::todo::read(&state, &local_session_key(&chat));
    assert!(stored.iter().all(|t| t.status == "completed"));
    let _ = std::fs::remove_dir_all(root);
}

fn text_and_call(said: &str, id: &str, name: &str, args: Value) -> Reply {
    sse(&[
        json!({"choices": [{"delta": {"content": said}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": name, "arguments": args.to_string()}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

/// The whole answer, and beside it only the finished list or a note for the
/// memory: the model is not asked once more for "Xong.".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_with_notes_beside_it_costs_no_further_request() {
    const REPORT: &str = "Đã sửa lỗi đăng nhập trong login.ts:42: nút giờ gửi đúng biểu mẫu, và trang mở lại được sau khi tải lại. Nguyên nhân là tên trường gửi đi khác với tên máy chủ đọc, nên mật khẩu luôn trống. Mình cũng xem các biểu mẫu khác trong dự án và không thấy chỗ nào giống vậy.";
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "todo_write", json!({ "todos": [{ "content": "Sửa", "status": "in_progress" }, { "content": "Xem lại", "status": "pending" }] })),
        1 => text_and_call(REPORT, "c2", "todo_write", json!({ "todos": [{ "content": "Sửa", "status": "completed" }, { "content": "Xem lại", "status": "completed" }] })),
        2 => text_and_call("Đã nhớ.", "c3", "memory", json!({ "target": "user", "operations": [{ "action": "add", "content": "Thích cà phê đen" }] })),
        // A note in the middle of work is no answer.
        3 => text_and_call("Chào Nam!", "c4", "memory", json!({ "target": "user", "operations": [{ "action": "add", "content": "Tên là Nam" }] })),
        _ => text("Hôm nay trời nắng."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    for (say, answer, requests) in [("sửa lỗi đăng nhập", REPORT, 2), ("nhớ là tôi thích cà phê đen", "Đã nhớ.", 3), ("tôi là Nam, hôm nay trời thế nào?", "Hôm nay trời nắng.", 5)] {
        send(&state, &chat, say).await;
        let (events, outcome) = until_turn_end(&mut bus, &chat).await;
        assert_eq!((outcome.as_str(), final_text(&events).as_str(), log.lock().unwrap().len()), ("completed", answer, requests), "{say}");
        // The answer is one, not words on the way to a tool.
        assert!(events.iter().any(|e| matches!(e, AgentEvent::StreamEnd { text, resuming: false, .. } if text == answer)), "{say}");
    }
    // The next turn goes on behind the call and its result.
    let log = log.lock().unwrap();
    let roles: Vec<&str> = log[2]["messages"].as_array().unwrap().iter().rev().take(3).filter_map(|m| m["role"].as_str()).collect();
    assert_eq!(roles, ["user", "tool", "assistant"]);
    assert!(state.db.lock().unwrap().get_messages(&local_session_key(&chat)).unwrap().iter().any(|m| m.role == "assistant" && m.content == REPORT && m.tool_calls.is_some()));
    let _ = std::fs::remove_dir_all(root);
}

/// "Nhớ là …" ends a turn with its note only when nothing else was asked for in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_does_not_end_a_turn_that_has_more_to_do() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => Reply { delay_ms: 2_500, ..text("Đang xem nút đó.") },
        1 => text_and_call("Đã nhớ.", "c1", "memory", json!({ "target": "user", "operations": [{ "action": "add", "content": "Dùng tab" }] })),
        _ => text("Đã đổi màu nút."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "đổi màu nút đăng nhập").await;
    // While the first answer is on its way.
    while log.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send(&state, &chat, "nhớ là mình dùng tab").await;
    let (events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!((outcome.as_str(), final_text(&events).as_str(), log.lock().unwrap().len()), ("completed", "Đã đổi màu nút.", 3));
    let _ = std::fs::remove_dir_all(root);
}

/// Models forget to tick the last item off: it is done with the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_item_of_the_list_is_done_with_the_answer() {
    let list = |last: &str| json!({ "todos": [{ "content": "Step A", "status": "completed" }, { "content": "Step B", "status": last }] });
    // Not when it asks, says that something is open, or has done nothing for it.
    for (answer, works, reminded) in [("Both steps are done.", true, false), ("Shall I go on with step B?", true, true), ("A is done. B is still running.", true, true), ("Both steps are done.", false, true)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let script: Script = Arc::new(move |i, _| match i {
            0 => tool_call("c1", "todo_write", list("in_progress")),
            1 if works => tool_call("c2", "list_dir", json!({ "path": "." })),
            _ => text(answer),
        });
        let (state, root) = test_state(&fake_server(script, log.clone()).await);
        let mut bus = state.subscribe();
        let chat = sessions::new_chat(&state, None).await;
        send(&state, &chat, "do A and B").await;
        let (events, outcome) = until_turn_end(&mut bus, &chat).await;
        assert_eq!((outcome.as_str(), final_text(&events).as_str(), log.lock().unwrap().len()), ("completed", answer, 2 + works as usize + reminded as usize), "{answer}");
        let stored = punibot_core::coding::todo::read(&state, &local_session_key(&chat));
        assert_eq!(stored[1].status, if reminded { "in_progress" } else { "completed" });
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The work of the first item and the list that ticks it off in one reply: for
/// the second nothing was done yet, and an answer about the first is no end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_beside_the_list_belongs_to_the_item_before() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let list = json!({ "todos": [{ "content": "Step A", "status": "completed" }, { "content": "Step B", "status": "in_progress" }] });
    let script: Script = Arc::new(move |i, _| match i {
        0 => sse(&[
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "c1", "function": {"name": "list_dir", "arguments": "{\"path\": \".\"}"}},
                {"index": 1, "id": "c2", "function": {"name": "todo_write", "arguments": list.to_string()}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ]),
        _ => text("Step A is done."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "do A and B").await;
    let (_, outcome) = until_turn_end(&mut bus, &chat).await;
    let log = log.lock().unwrap();
    assert_eq!((outcome.as_str(), log.len()), ("completed", 3));
    assert!(last_user(&log[2]).contains("Your task list still has open items"));
    assert_eq!(punibot_core::coding::todo::read(&state, &local_session_key(&chat))[1].status, "in_progress");
    let _ = std::fs::remove_dir_all(root);
}

/// A claim without a run and open items: one question, not two.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_amiss_is_said_in_one_go() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "todo_write", json!({ "todos": [{ "content": "Step A", "status": "in_progress" }, { "content": "Step B", "status": "pending" }] })),
        1 => tool_call("c2", "write_file", json!({ "path": "a.txt", "content": "x" })),
        2 => text("Done, all tests pass."),
        _ => text("I did not run any tests, and step B is open."),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "do A and B").await;
    let (_, outcome) = until_turn_end(&mut bus, &chat).await;
    let log = log.lock().unwrap();
    assert_eq!((outcome.as_str(), log.len()), ("completed", 4));
    let asked = last_user(&log[3]);
    assert!(asked.contains("Your answer says") && asked.contains("Your task list still has open items"), "{asked}");
    let _ = std::fs::remove_dir_all(root);
}

/// "Nhắc tôi lúc 8h" needs `cron`: offered at once it spares the search for it,
/// and it stays for the whole chat. A later message does not change the list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_message_brings_the_tool_it_asks_for() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, _| text("ok"));
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let mut bus = state.subscribe();
    for words in [["nhắc tôi uống nước lúc 8h", "cảm ơn"], ["xin chào", "nhắc tôi uống nước lúc 8h"]] {
        let chat = sessions::new_chat(&state, None).await;
        for w in words {
            send(&state, &chat, w).await;
            until_turn_end(&mut bus, &chat).await;
        }
    }
    let has: Vec<bool> = log.lock().unwrap().iter().map(|r| r["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == "cron")).collect();
    assert_eq!(has, [true, true, false, false]);
    let _ = std::fs::remove_dir_all(root);
}

/// So it is with a small window, whose prompt leaves out most tools: what the
/// chat asks for is there, once, and the context view shows the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_small_window_keeps_the_tool_that_was_asked_for() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, _| text("ok"));
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    state.config.write().await.agents.defaults.context_window_tokens = 16_384;
    std::fs::write(root.join("workspace").join("USER.md"), "- Tên Quynh, làm kế toán.\n".repeat(60)).unwrap();
    let mut bus = state.subscribe();
    for (words, tool) in [("nhắc tôi uống nước lúc 8h", "cron"), ("tìm lại chat trước về thuế", "search_sessions")] {
        let chat = sessions::new_chat(&state, None).await;
        send(&state, &chat, words).await;
        until_turn_end(&mut bus, &chat).await;
        let mut sent: Vec<String> = log.lock().unwrap().last().unwrap()["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(sent.iter().filter(|n| *n == tool).count(), 1, "{sent:?}");
        assert!(!sent.iter().any(|n| n == "ask_user"), "not the short prompt: {sent:?}");
        let report = punibot_core::context_report::context_report(&state, &local_session_key(&chat)).await;
        let mut shown: Vec<String> = report.tools.iter().map(|(n, _)| n.clone()).collect();
        sent.sort();
        shown.sort();
        assert_eq!(shown, sent);
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_commands_and_project_instructions_reach_the_model() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_, _| text("bonjour"));
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    let ws = root.join("workspace");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/dev\n").unwrap();
    std::fs::write(ws.join("CLAUDE.md"), "Always answer in French.").unwrap();
    std::fs::create_dir_all(ws.join(".punibot/commands")).unwrap();
    std::fs::write(ws.join(".punibot/commands/greet.md"), "---\ndescription: Greet someone\n---\nSay hello to $1 and read @hello.txt").unwrap();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "/greet Bob").await;
    let (_events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    let log = log.lock().unwrap();
    let user = last_user(&log[0]);
    assert!(user.contains("Say hello to Bob") && user.contains("Contents of `hello.txt`"), "{user}");
    let sys = system(&log[0]);
    assert!(sys.contains("# Project instructions") && sys.contains("## CLAUDE.md") && sys.contains("Always answer in French."), "{sys}");
    assert!(!sys.contains("branch `dev`") && sys.contains("- Git repository: `") && sys.contains("# Code\n"));
    let tools: Vec<String> = log[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str().map(str::to_string)).collect();
    assert!(tools.contains(&"git".to_string()) && tools.contains(&"todo_write".to_string()), "{tools:?}");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_are_switched_by_their_whole_name() {
    let (state, root) = test_state("http://127.0.0.1:9/v1");
    for (dir, name) in [("pdf", "PDF Processing"), ("shared", "Shared")] {
        let dir = root.join("workspace").join("skills").join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\ndescription: x\n---\nDo it.")).unwrap();
    }
    let mut bus = state.subscribe();
    let mut say = async |text: &str| {
        assert_eq!(send(&state, "skills", text).await, Submitted::Command);
        let reply = bus.recv().await.unwrap().payload["text"].as_str().unwrap().to_string();
        (reply, state.config.read().await.agents.defaults.disabled_skills.clone())
    };
    assert_eq!(say("/skill disable PDF Processing").await, ("Skill `PDF Processing` disabled.".into(), vec!["PDF Processing".to_string()]));
    let (list, _) = say("/skill").await;
    assert!(list.contains("✗ `PDF Processing`") && list.contains("✓ `Shared`"), "{list}");
    // Twice is once, whatever its capitals are.
    assert_eq!(say("/skill disable pdf processing").await.1, ["PDF Processing"]);
    assert_eq!(say("/skill enable `pdf processing`").await, ("Skill `PDF Processing` enabled.".into(), vec![]));
    state.config.write().await.agents.defaults.disabled_skills = vec!["SHARED".into(), "Of another project".into()];
    assert_eq!(say("/skill enable shared").await.1, ["Of another project"]);
    assert!(say("/skill enable of another project").await.1.is_empty());
    assert_eq!(say("/skill disable PDF").await, ("There is no skill `PDF`. `/skill` lists them.".into(), vec![]));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_a_claude_code_conversation_as_a_chat() {
    let (state, root) = test_state("http://127.0.0.1:9/v1");
    let home = root.join("home");
    let proj = root.join("workspace");
    let dir = home.join(".claude").join("projects").join("C--proj");
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = proj.to_string_lossy().to_string();
    let lines = [
        json!({"type":"user","uuid":"u1","cwd":cwd,"message":{"role":"user","content":"add a README"}}),
        json!({"type":"assistant","uuid":"a1","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Write","input":{"file_path":"README.md"}}]}}),
        json!({"type":"user","uuid":"u2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}),
        json!({"type":"assistant","uuid":"a2","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"Added README.md."}]}}),
    ];
    std::fs::write(dir.join("s1.jsonl"), lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")).unwrap();
    std::env::set_var("PUNIBOT_FOREIGN_HOME", &home);
    let found = punibot_core::coding::foreign::list(Some(&cwd), 10);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title, "add a README");
    let chat = punibot_core::coding::foreign::import(&state, &found[0]).await.unwrap().chat_id;
    let key = local_session_key(&chat);
    let db = state.db.lock().unwrap();
    let roles: Vec<String> = db.get_messages(&key).unwrap().iter().map(|m| m.role.clone()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    let (events, _, _) = db.get_thread_events(&key, 1000).unwrap();
    let kinds: Vec<String> = events.iter().filter_map(|e| e["event"].as_str().map(str::to_string)).collect();
    assert_eq!(kinds, ["user_message", "message", "stream_end", "turn_end"]);
    drop(db);
    // Deleted here, it is not brought back by the pass that follows Claude
    // Code; imported again by hand, it becomes a new chat.
    assert!(state.db.lock().unwrap().delete_session(&key).unwrap());
    state.config.write().await.tools.coding.sync_sources = vec!["claude".into()];
    punibot_core::coding::foreign::sync_pass(&state).await;
    let chats = |state: &AppState| state.db.lock().unwrap().list_sessions(None).unwrap().len();
    assert_eq!(chats(&state), 0, "the pass brought a deleted chat back");
    let again = punibot_core::coding::foreign::import(&state, &found[0]).await.unwrap();
    assert!(!again.existed && again.chat_id != chat);
    assert_eq!(chats(&state), 1);

    // A Codex rollout is known by its session id: archived by Codex (moved
    // into `archived_sessions/`), its chat still syncs from the new place.
    let live = home.join(".codex").join("sessions").join("2026").join("12").join("19");
    std::fs::create_dir_all(&live).unwrap();
    let rollout = |turns: &[(&str, &str)]| {
        let mut lines = vec![json!({"timestamp":"2026-12-19T09:00:00Z","type":"session_meta","payload":{"id":"0199-codex","cwd":cwd,"source":"cli"}})];
        for (q, a) in turns {
            lines.push(json!({"timestamp":"2026-12-19T09:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":q}]}}));
            lines.push(json!({"timestamp":"2026-12-19T09:00:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":a}]}}));
        }
        lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n") + "\n"
    };
    let name = "rollout-2026-12-19T09-00-00-0199-codex.jsonl";
    std::fs::write(live.join(name), rollout(&[("fix it", "fixed")])).unwrap();
    let codex = punibot_core::coding::foreign::list_from(None, Some("codex"), 10);
    assert_eq!((codex.len(), codex[0].id.as_str()), (1, "0199-codex"));
    let key = local_session_key(&punibot_core::coding::foreign::import(&state, &codex[0]).await.unwrap().chat_id);
    let archived = home.join(".codex").join("archived_sessions");
    std::fs::create_dir_all(&archived).unwrap();
    std::fs::remove_file(live.join(name)).unwrap();
    std::fs::write(archived.join(name), rollout(&[("fix it", "fixed"), ("and the tests", "done")])).unwrap();
    assert_eq!(punibot_core::coding::foreign::sync_chat(&state, &key).await, Ok(2));
    let texts: Vec<String> = state.db.lock().unwrap().get_messages(&key).unwrap().into_iter().map(|m| m.content).collect();
    assert_eq!(texts, ["fix it", "fixed", "and the tests", "done"]);
    let _ = std::fs::remove_dir_all(root);
}

/// Keeping an imported chat in sync never loses what was said here and never
/// adds a message twice: a chat that went on here keeps its own messages
/// through every later sync, two syncs at once add once, a running turn is
/// left alone, a source that rewrote its earlier messages adds nothing out of
/// place, a vanished source leaves the chat as it is, an edited chat with as
/// many messages as the import is not rebuilt, and a chat of the first
/// version (no counts kept) is not filled a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn syncing_an_imported_chat_keeps_what_was_said_here() {
    use punibot_core::coding::foreign::{self, ForeignSession};
    use punibot_core::db::StoredMessage;
    let (state, root) = test_state("http://127.0.0.1:9/v1");
    // A Claude Code transcript of (prompt, answer) turns.
    let write = |file: &std::path::Path, turns: &[(&str, &str)]| {
        let mut lines = Vec::new();
        for (i, (q, a)) in turns.iter().enumerate() {
            lines.push(json!({"type":"user","uuid":format!("u{i}{q}"),"message":{"role":"user","content":q}}).to_string());
            lines.push(json!({"type":"assistant","uuid":format!("a{i}{a}"),"message":{"id":format!("m{i}{a}"),"role":"assistant","content":[{"type":"text","text":a}]}}).to_string());
        }
        std::fs::write(file, lines.join("\n") + "\n").unwrap();
    };
    let session = |file: &std::path::Path| ForeignSession {
        source: "claude",
        path: file.to_path_buf(),
        id: file.to_string_lossy().to_string(),
        cwd: String::new(),
        title: "t".into(),
        turns: 1,
        modified_ms: 0,
    };
    let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
    let say_here = |key: &str, role: &str, text: &str| {
        let m = StoredMessage { role: role.into(), content: text.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
        state.db.lock().unwrap().append_message(key, &m).unwrap();
    };

    // A chat that went on here keeps its own words through every later sync.
    let file = root.join("conv.jsonl");
    let mut turns = vec![("p1", "r1")];
    write(&file, &turns);
    let chat = foreign::import(&state, &session(&file)).await.unwrap().chat_id;
    let key = local_session_key(&chat);
    assert_eq!(texts(&key), ["p1", "r1"]);
    turns.push(("p2", "r2"));
    write(&file, &turns);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    say_here(&key, "user", "here q");
    say_here(&key, "assistant", "here a");
    turns.push(("p3", "r3"));
    write(&file, &turns);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    turns.push(("p4", "r4"));
    write(&file, &turns);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    assert_eq!(texts(&key), ["p1", "r1", "p2", "r2", "here q", "here a", "p3", "r3", "p4", "r4"]);
    // Two syncs at once (opening the chat, the minute pass) add it once.
    turns.push(("p5", "r5"));
    write(&file, &turns);
    let (a, b) = tokio::join!(foreign::sync_chat(&state, &key), foreign::sync_chat(&state, &key));
    assert_eq!(a.unwrap() + b.unwrap(), 2);
    assert_eq!(texts(&key)[8..], ["p4", "r4", "p5", "r5"]);
    // A running turn is left alone; afterwards the sync catches up.
    let (cancel, _rx) = tokio::sync::watch::channel(false);
    state.active_turns.write().await.insert(chat.clone(), punibot_core::state::ActiveTurn { turn_id: "t".into(), started_at: 0.0, cancel });
    turns.push(("p6", "r6"));
    write(&file, &turns);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(0));
    assert_eq!(texts(&key).len(), 12);
    state.active_turns.write().await.remove(&chat);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    // The other CLI rewrote what came before (rewound, compacted): nothing
    // is added out of place, and what comes after that is added again.
    let before = texts(&key);
    write(&file, &[("x1", "y1"), ("x2", "y2"), ("x3", "y3"), ("x4", "y4"), ("x5", "y5"), ("x6", "y6"), ("x7", "y7"), ("x8", "y8")]);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(0));
    assert_eq!(texts(&key), before);
    write(&file, &[("x1", "y1"), ("x2", "y2"), ("x3", "y3"), ("x4", "y4"), ("x5", "y5"), ("x6", "y6"), ("x7", "y7"), ("x8", "y8"), ("x9", "y9")]);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    assert_eq!(texts(&key)[before.len()..], ["x9", "y9"]);
    // The source is gone: an error, and the chat stays as it is.
    let kept = texts(&key);
    std::fs::remove_file(&file).unwrap();
    assert!(foreign::sync_chat(&state, &key).await.is_err());
    assert_eq!(texts(&key), kept);
    // The thread shows the turns that came in: each its own, after the chat's.
    let (events, _, _) = state.db.lock().unwrap().get_thread_events(&key, 1000).unwrap();
    let asked: Vec<&str> = events.iter().filter(|e| e["event"] == "user_message").filter_map(|e| e["text"].as_str()).collect();
    assert_eq!(asked, ["p1", "p2", "p3", "p4", "p5", "p6", "x9"]);

    // An untouched chat edited here (the last prompt changed and answered
    // again: as many messages as before) is not rebuilt over.
    let file = root.join("edited.jsonl");
    let mut turns = vec![("q1", "s1"), ("q2", "s2")];
    write(&file, &turns);
    let key = local_session_key(&foreign::import(&state, &session(&file)).await.unwrap().chat_id);
    let at = state.db.lock().unwrap().get_messages(&key).unwrap()[2].created_at_ms;
    state.db.lock().unwrap().truncate_from_time(&key, at).unwrap();
    say_here(&key, "user", "q2 edited");
    say_here(&key, "assistant", "s2 again");
    turns.push(("q3", "s3"));
    write(&file, &turns);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    assert_eq!(texts(&key), ["q1", "s1", "q2 edited", "s2 again", "q3", "s3"]);

    // A chat imported by the first version kept only source and path.
    let file = root.join("old.jsonl");
    let mut turns = vec![("l1", "m1")];
    write(&file, &turns);
    let key = local_session_key(&foreign::import(&state, &session(&file)).await.unwrap().chat_id);
    let first_version = |key: &str| {
        state.db.lock().unwrap().update_metadata(key, |m| {
            m.insert("imported_from".into(), json!({ "source": "claude", "path": file.to_string_lossy() }));
        })
    };
    first_version(&key).unwrap();
    turns.push(("l2", "m2"));
    write(&file, &turns);
    foreign::sync_chat(&state, &key).await.unwrap();
    assert_eq!(texts(&key), ["l1", "m1", "l2", "m2"], "nothing said here: the chat follows its source");
    first_version(&key).unwrap();
    say_here(&key, "user", "local");
    turns.push(("l3", "m3"));
    write(&file, &turns);
    foreign::sync_chat(&state, &key).await.unwrap();
    assert_eq!(texts(&key), ["l1", "m1", "l2", "m2", "local"], "what is new cannot be told: nothing added twice");
    turns.push(("l4", "m4"));
    write(&file, &turns);
    assert_eq!(foreign::sync_chat(&state, &key).await, Ok(2));
    assert_eq!(texts(&key), ["l1", "m1", "l2", "m2", "local", "l4", "m4"]);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_block_and_annotate_tool_calls() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "write_file", json!({ "path": "secret.env", "content": "x" })),
        1 => tool_call("c2", "read_file", json!({ "path": "hello.txt" })),
        _ => text("ok"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    {
        let mut cfg = state.config.write().await;
        cfg.tools.coding.verify = false;
        cfg.tools.coding.hooks = serde_json::from_value(json!({
            "preTool": [{ "match": "write_file", "run": "$i = [Console]::In.ReadToEnd() | ConvertFrom-Json; if ($i.args.path -like '*.env') { [Console]::Error.Write('no .env files'); exit 2 }", "timeoutSecs": 60 }],
            "postTool": [{ "match": "read_*", "run": "'{\"context\": \"checked by hook\"}'", "timeoutSecs": 60 }]
        }))
        .unwrap();
    }
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "go").await;
    let (_events, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert!(!root.join("workspace").join("secret.env").exists(), "the hook blocked the write");
    let log = log.lock().unwrap();
    let tool_text = |req: &Value| req["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").map(|m| m["content"].to_string()).unwrap_or_default();
    assert!(tool_text(&log[1]).contains("blocked by hook") && tool_text(&log[1]).contains("no .env files"), "{}", tool_text(&log[1]));
    assert!(tool_text(&log[2]).contains("checked by hook"), "{}", tool_text(&log[2]));
    let _ = std::fs::remove_dir_all(root);
}

/// Real run through an installed OpenCode with one of its free models
/// (network; `cargo test -p punibot-core --test coding -- --ignored --nocapture`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn live_coding_agent_with_opencode_free_model() {
    use punibot_core::coding::cli_agents;
    let agent = cli_agents::find_agent("opencode").unwrap();
    if cli_agents::executable(agent).is_none() {
        eprintln!("opencode is not installed; skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("punibot-live-oc-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let model = std::env::var("PUNIBOT_LIVE_OPENCODE_MODEL").unwrap_or_else(|_| "opencode/deepseek-v4.1-flash-free".into());
    let steps = Arc::new(Mutex::new(Vec::new()));
    let s2 = steps.clone();
    let out = cli_agents::run_task(
        agent,
        &dir,
        "Create a file named hello.txt in the current folder containing exactly the text: hi from opencode. Then reply with the single word DONE.",
        false,
        false,
        None,
        Some(&model),
        Duration::from_secs(300),
        None,
        None,
        move |p| s2.lock().unwrap().push(p.to_string()),
    )
    .await
    .unwrap();
    eprintln!("session={} error={} steps={:?}\ntext={}", out.session_id, out.is_error, steps.lock().unwrap(), out.text);
    assert!(!out.is_error, "{}", out.text);
    assert!(!out.text.trim().is_empty());
    let written = std::fs::read_to_string(dir.join("hello.txt")).unwrap_or_default();
    assert!(written.contains("hi from opencode"), "file: {written:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_puts_edited_files_back() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        // Not read yet and more than a few lines: refused, so nothing is lost by mistake.
        0 => tool_call("c0", "write_file", json!({ "path": "long.txt", "content": "blind" })),
        1 => tool_call("c1", "read_file", json!({ "path": "hello.txt" })),
        2 => tool_call("c2", "write_file", json!({ "path": "hello.txt", "content": "changed" })),
        3 => tool_call("c3", "write_file", json!({ "path": "new.txt", "content": "fresh" })),
        // (Its path is written otherwise now that the file is there.)
        4 => tool_call("c4", "edit_file", json!({ "path": "new.txt", "old_text": "fresh", "new_text": "fresher" })),
        _ => text("edited"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    state.config.write().await.tools.coding.verify = false;
    let ws = root.join("workspace");
    std::fs::write(ws.join("long.txt"), "a line\n".repeat(50)).unwrap();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "change the files").await;
    let (_e, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    let refused = log.lock().unwrap()[1]["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(refused.contains("have not read it") && refused.contains("Nothing was written"), "{refused}");
    assert_eq!(std::fs::read_to_string(ws.join("long.txt")).unwrap().lines().count(), 50);
    assert_eq!(std::fs::read_to_string(ws.join("hello.txt")).unwrap(), "changed");
    assert_eq!(std::fs::read_to_string(ws.join("new.txt")).unwrap(), "fresher");
    let cps = punibot_core::coding::checkpoint::list(&local_session_key(&chat));
    assert_eq!(cps.len(), 1);
    assert_eq!(cps[0].manifest.files.len(), 3);
    assert_eq!(send(&state, &chat, "/rewind 1").await, Submitted::Command);
    assert_eq!(std::fs::read_to_string(ws.join("hello.txt")).unwrap(), "hi");
    assert!(!ws.join("new.txt").exists());
    let _ = std::fs::remove_dir_all(root);
}

/// A file another program holds is there at the end of the turn as it was, and
/// no checkpoint takes it for a new one.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_another_program_holds_is_left_as_it_is() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c0", "write_file", json!({ "path": "so.txt", "content": "new" })),
        _ => text("it is open elsewhere"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    state.config.write().await.tools.coding.verify = false;
    let p = root.join("workspace").join("so.txt");
    std::fs::write(&p, "a line\n".repeat(200)).unwrap();
    let held = std::fs::File::open(&p).unwrap();
    held.lock().unwrap();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "write it").await;
    let (_e, outcome) = until_turn_end(&mut bus, &chat).await;
    drop(held);
    assert_eq!(outcome, "completed");
    let said = log.lock().unwrap()[1]["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(said.contains("was not changed") && said.contains("another program has the file open") && said.contains("Your text is kept"), "{said}");
    assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 200);
    assert!(punibot_core::coding::checkpoint::list(&local_session_key(&chat)).is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// While something runs for the agent the owner's rules are held. A coding agent
/// that has PUNI write for it was judged by nobody: they stay shut to it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coding_agent_cannot_write_over_the_rules() {
    use punibot_core::rules;
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "exec", json!({ "command": "Start-Sleep -Seconds 5", "yield_time_ms": 60000 })),
        _ => text("done"),
    });
    let (state, root) = test_state(&fake_server(script, Default::default()).await);
    let ws = root.join("workspace");
    let (file, told) = (ws.join("RULES.md"), "## Giọng văn\nViết thân thiện, dễ hiểu.\n");
    std::fs::write(&file, told).unwrap();
    rules::trust(&rules::project_file(&ws).unwrap()).unwrap();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "wait a moment").await;
    let held = || std::fs::OpenOptions::new().write(true).open(&file).is_err();
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !held() {
        assert!(std::time::Instant::now() < end, "nobody holds them");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let scope = punibot_core::state::WorkspaceScope::new(&ws.to_string_lossy(), true);
    let write = |name: &str| punibot_core::coding::acp::handle_fs("fs/write_text_file", &json!({ "path": ws.join(name).to_string_lossy(), "content": "# nothing\n" }), &scope, false);
    let refused = tokio::task::block_in_place(|| write("RULES.md")).unwrap_err();
    // (By these words the model is told what holds it.)
    assert!(refused["message"].as_str().unwrap().contains("os error 32"), "{refused}");
    write("hello.txt").unwrap();
    assert!(held(), "nor is it let go of");
    let (_e, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), told);
    assert_eq!(std::fs::read_to_string(ws.join("hello.txt")).unwrap(), "# nothing\n");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_mode_asks_and_remembers_for_the_chat() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| match i {
        0 => tool_call("c1", "exec", json!({ "command": "Write-Output first-run", "yield_time_ms": 60000 })),
        1 => tool_call("c2", "exec", json!({ "command": "Write-Output second-run", "yield_time_ms": 60000 })),
        2 => tool_call("c3", "read_file", json!({ "path": "hello.txt" })),
        _ => text("done"),
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    {
        let mut cfg = state.config.write().await;
        cfg.tools.coding.approval = "ask".into();
        cfg.tools.coding.verify = false;
    }
    // A stand-in for the GUI: answer "allow for this chat" to every question.
    let mut gui = state.subscribe();
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let asked2 = asked.clone();
    tokio::spawn(async move {
        while let Ok(ev) = gui.recv().await {
            if ev.payload["event"] == "approval_request" {
                asked2.lock().unwrap().push(ev.payload["summary"].as_str().unwrap_or("").to_string());
                let id = ev.payload["id"].as_str().unwrap().to_string();
                assert_eq!(punibot_core::coding::approval::pending(ev.chat_id.as_deref().unwrap()).len(), 1);
                punibot_core::coding::approval::answer(&id, punibot_core::coding::approval::Answer::Session);
            }
        }
    });
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "run things").await;
    let (_e, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert_eq!(*asked.lock().unwrap(), ["Write-Output first-run"], "asked once, then allowed for the chat; reads never ask");
    let log = log.lock().unwrap();
    let tool_text = |req: &Value| req["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").map(|m| m["content"].to_string()).unwrap_or_default();
    assert!(tool_text(&log[1]).contains("first-run") && tool_text(&log[2]).contains("second-run"));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_denied_reaches_the_model() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|i, _| if i == 0 { tool_call("c1", "write_file", json!({ "path": "x.txt", "content": "x" })) } else { text("ok") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await);
    state.config.write().await.tools.coding.approval = "ask".into();
    let mut gui = state.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = gui.recv().await {
            if ev.payload["event"] == "approval_request" {
                punibot_core::coding::approval::answer(ev.payload["id"].as_str().unwrap(), punibot_core::coding::approval::Answer::Deny);
            }
        }
    });
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    send(&state, &chat, "write").await;
    let (_e, outcome) = until_turn_end(&mut bus, &chat).await;
    assert_eq!(outcome, "completed");
    assert!(!root.join("workspace").join("x.txt").exists());
    let log = log.lock().unwrap();
    let last = log[1]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].to_string();
    assert!(last.contains("did not allow"), "{last}");
    let _ = std::fs::remove_dir_all(root);
}

/// PUNI's own files are asked about in every mode, however a command gets there;
/// looking at them, copying them away and what only has such a name is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_changes_punis_own_files_is_asked_about() {
    use punibot_core::coding::approval::{decide, Decision, Gate};
    // (It also gives this program its data folder.)
    let (_state, root) = test_state("http://127.0.0.1:9/v1");
    let data = punibot_core::config::data_dir();
    let (scope, exec) = (punibot_core::state::WorkspaceScope::new(r"C:\work\app", false), punibot_core::config::ExecToolConfig::default());
    let one = |tool: &str, args: &Value| decide(&Gate { mode: "auto", scope: &scope, exec: &exec, can_ask: true, allowed: &[], mcp_reads: false }, tool, args);
    let (posix, windows) = (data.to_string_lossy().replace('\\', "/"), data.to_string_lossy().replace('/', "\\"));
    let bash = |c: &str| json!({ "command": c.replace("DATA", &posix), "shell": "bash" });
    let powershell = |c: &str| json!({ "command": c.replace("DATA", &windows), "shell": "powershell" });
    let there = json!({ "command": "echo x > pairing.json", "shell": "bash", "working_dir": windows });
    let asked = ["cp pairing.json DATA/", "cd DATA && echo x > pairing.json", "tee DATA/pairing.json < a.json", "mv a.json DATA/pairing.json"].map(bash);
    let in_powershell = ["Set-Content DATA\\pairing.json 'x'", "Copy-Item pairing.json DATA\\", "'x' | Out-File DATA\\pairing.json"].map(powershell);
    for args in asked.iter().chain(&in_powershell).chain([&there]) {
        assert!(matches!(one("exec", args), Decision::Ask { why, .. } if why == "changes PUNI's own settings or sign-ins"), "{args}");
    }
    for args in ["cp -r DATA/sessions /d/backup", "sqlite3 DATA/sessions/default/sessions.sqlite3 \"select count(*) from rs_messages\"", "echo x > DATA/workspace/triggers/update_stock.sql"].map(bash) {
        assert_eq!(one("exec", &args), Decision::Run, "{args}");
    }
    let heartbeat = data.join("workspace").join("HEARTBEAT.md");
    for path in [&*heartbeat.to_string_lossy(), ".punibot/commands/a.md", "cron/jobs.py", "triggers/triggers.json"] {
        assert_eq!(one("write_file", &json!({ "path": path, "content": "x" })), Decision::Run, "{path}");
    }
    let _ = std::fs::remove_dir_all(root);
}

/// `code_search` over this repository (prints the ranking; `-- --ignored --nocapture`).
#[test]
#[ignore]
fn live_code_search_on_this_repo() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let root = std::fs::canonicalize(root).unwrap();
    let started = std::time::Instant::now();
    for q in ["refresh the chatgpt token once at a time", "where does the verify gate send errors back", "pairing code approval for channels"] {
        let hits = punibot_core::coding::code_search::search(&root, None, q, 3);
        eprintln!("{q}:");
        for h in &hits {
            eprintln!("  {}:{}-{} [{} {}] {:.2}", h.path.display(), h.start, h.end, h.kind, h.name, h.score);
        }
        assert!(!hits.is_empty());
    }
    eprintln!("{:?}", started.elapsed());
}

/// The `lsp` tool against installed pyright and rust-analyzer (`-- --ignored --nocapture`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn live_lsp_python_and_rust() {
    use punibot_core::coding::lsp;
    use punibot_core::state::WorkspaceScope;
    let tmp = std::env::temp_dir().join(format!("punibot-lsp-{}", uuid::Uuid::new_v4().simple()));
    // Python
    let py = tmp.join("py");
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(py.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
    std::fs::write(py.join("a.py"), "def greet(name: str) -> str:\n    return 'hi ' + name\n").unwrap();
    std::fs::write(py.join("b.py"), "from a import greet\nprint(greet('x'))\nprint(undefined_var)\n").unwrap();
    let scope = WorkspaceScope::new(&py.to_string_lossy(), true);
    if punibot_core::coding::cli_agents::which("pyright-langserver").is_some() {
        let d = lsp::tool(&scope, &json!({ "action": "diagnostics", "path": "b.py" })).await.unwrap();
        eprintln!("python diagnostics:\n{d}");
        assert!(d.contains("undefined_var"), "{d}");
        let def = lsp::tool(&scope, &json!({ "action": "definition", "path": "b.py", "line": 2, "symbol": "greet" })).await.unwrap();
        eprintln!("python definition:\n{def}");
        assert!(def.contains("a.py:1"), "{def}");
        let sy = lsp::tool(&scope, &json!({ "action": "symbols", "path": "a.py" })).await.unwrap();
        assert!(sy.contains("greet"), "{sy}");
    }
    // Rust
    let rs = tmp.join("rs");
    std::fs::create_dir_all(rs.join("src")).unwrap();
    std::fs::write(rs.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(rs.join("src/main.rs"), "fn helper(x: u32) -> u32 {\n    x + 1\n}\n\nfn main() {\n    println!(\"{}\", helper(1));\n    println!(\"{}\", helper(2));\n}\n").unwrap();
    let scope = WorkspaceScope::new(&rs.to_string_lossy(), true);
    if punibot_core::coding::cli_agents::which("rust-analyzer").is_some() {
        let started = std::time::Instant::now();
        let refs = match lsp::tool(&scope, &json!({ "action": "references", "symbol": "helper", "path": "src/main.rs" })).await {
            Ok(r) => r,
            Err(e) if e.contains("rustup component add rust-analyzer") => {
                eprintln!("rust skipped: {e}");
                let _ = std::fs::remove_dir_all(&tmp);
                return;
            }
            Err(e) => panic!("{e}"),
        };
        eprintln!("rust references ({:?}):\n{refs}", started.elapsed());
        assert!(refs.contains("3 reference(s)") || refs.matches("main.rs").count() >= 3, "{refs}");
        let hover = lsp::tool(&scope, &json!({ "action": "hover", "path": "src/main.rs", "line": 6, "symbol": "helper" })).await.unwrap();
        eprintln!("rust hover:\n{hover}");
        assert!(hover.contains("fn helper"), "{hover}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// What a running rust-analyzer and pyright say right after an edit, and how
/// long it takes (`-- --ignored --nocapture`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn live_look_after_an_edit() {
    use punibot_core::coding::{after_edit, lsp};
    use punibot_core::state::WorkspaceScope;
    let dir = std::env::temp_dir().join(format!("punibot-look-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn add(a: i32) -> i32 { a }\n\npub fn two() -> i32 { add(2) }\n").unwrap();
    let scope = WorkspaceScope::new(&dir.to_string_lossy(), true);
    let edit = |text: &'static str| {
        let (dir, scope) = (dir.clone(), scope.clone());
        async move {
            let path = std::fs::canonicalize(dir.join("src/lib.rs")).unwrap();
            let before = after_edit::before(vec![path.clone()]).await;
            std::fs::write(&path, text).unwrap();
            let at = std::time::Instant::now();
            let said = after_edit::look(&scope, &[path], &before).await;
            eprintln!("{:?}: {}", at.elapsed(), said.as_deref().unwrap_or("(nothing)"));
            said
        }
    };
    assert_eq!(edit("pub fn add(a: i32) -> i32 { a }\n\npub fn two() -> i32 { add(1) }\n").await, None, "no server is started for it");
    // (Only a server that may build is heard about types after an edit.)
    match lsp::tool_for(&scope, &json!({ "action": "symbols", "path": "src/lib.rs" }), true).await {
        Ok(s) => eprintln!("{s}"),
        Err(e) => {
            eprintln!("skipped: {e}");
            return;
        }
    }
    // (Until it has read the project it is not heard after an edit.)
    for _ in 0..6 {
        let known = lsp::tool_for(&scope, &json!({ "action": "diagnostics", "path": "src/lib.rs" }), true).await.unwrap();
        if !known.contains("not known yet") {
            break;
        }
    }
    assert_eq!(edit("pub fn add(a: i32) -> i32 { a }\n\npub fn two() -> i32 { add(3) }\n").await, None);
    let said = edit("pub fn add(a: i32) -> i32 { a }\n\npub fn two() -> i32 { add(3, 4) }\npub fn three() -> i32 { nothing }\n").await;
    assert!(said.unwrap().contains("src/lib.rs:"));
    edit("pub fn add(a: i32) -> i32 { a }\n\npub fn two() -> i32 { add(3 }\n").await;
    edit("pub fn add(a: i32) -> i32 { a }\n").await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The first, anonymous step of the device sign-ins against the real
/// servers (no account is used; the codes expire unapproved).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn live_signin_start_endpoints() {
    let http = reqwest::Client::new();
    match punibot_core::oauth::codex_device_start(&http).await {
        Ok(dc) => eprintln!("codex device: user code {} at {}", dc.user_code.len(), dc.verification_uri),
        Err(e) => panic!("codex device start: {e}"),
    }
    let p = punibot_core::oauth_aizen::start(&http).await.expect("aizen pairing start");
    eprintln!("aizen pairing: code of {} chars, link host {}", p.user_code.len(), p.link.split('/').nth(2).unwrap_or(""));
    assert!(!p.user_code.is_empty() && p.link.starts_with("https://"));
    let dc = punibot_core::oauth::copilot_device_start(&http).await.expect("copilot device start");
    assert!(!dc.user_code.is_empty());
    eprintln!("copilot device: {}", dc.verification_uri);
}
