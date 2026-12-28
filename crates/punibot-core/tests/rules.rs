//! The owner's rules (Settings → Rules) against a scripted fake OpenAI
//! server: they head the system prompt, their words stand behind every
//! message, code holds answers and tool calls to them without one request
//! more, what code cannot put right is written again, and what is still wrong
//! after that is forced.

use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent, BusEvent};
use punibot_core::coding::approval;
use punibot_core::rules::{parse, Rule, Settings};
use punibot_core::sessions;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

fn text(t: &str) -> String {
    let mut body = String::new();
    for c in [
        json!({"choices": [{"delta": {"content": t}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}),
    ] {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// The answer as it streams, in these pieces.
fn pieces(list: &[&str]) -> String {
    let mut body: String = list.iter().map(|t| format!("data: {}\n\n", json!({"choices": [{"delta": {"content": t}}]}))).collect();
    body.push_str(&format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})));
    body
}

fn tool_calls(calls: &[(&str, &str, Value)]) -> String {
    let list: Vec<Value> = calls.iter().enumerate().map(|(i, (id, name, args))| json!({"index": i, "id": id, "function": {"name": name, "arguments": args.to_string()}})).collect();
    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": {"tool_calls": list}}]}), json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}))
}

fn tool_call(id: &str, name: &str, args: Value) -> String {
    tool_calls(&[(id, name, args)])
}

type Script = Arc<dyn Fn(&Value) -> String + Send + Sync>;

/// Serves `/v1/chat/completions` from `script`; records every request body.
async fn fake_server(script: Script, log: Arc<Mutex<Vec<Value>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (script, log) = (script.clone(), log.clone());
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
                        while buf.len() < pos + 4 + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        break (pos + 4, len);
                    }
                };
                let req: Value = serde_json::from_slice(&buf[start..start + len]).unwrap_or(Value::Null);
                log.lock().unwrap().push(req.clone());
                let body = script(&req);
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn test_state(api_base: &str, rules: Settings) -> (Arc<AppState>, std::path::PathBuf) {
    punibot_core::island::set_lang("en");
    let root = std::env::temp_dir().join(format!("punibot-rules-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert("custom".to_string(), ProviderConfig { api_base: Some(api_base.to_string()), api_key: Some("test".to_string()), ..Default::default() });
    rules.write(&mut cfg);
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    (AppState::new(cfg, db), root)
}

async fn until_turn_end(bus: &mut broadcast::Receiver<BusEvent>, chat_id: &str) -> Vec<AgentEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    loop {
        let ev = tokio::time::timeout_at(deadline, bus.recv()).await.expect("turn timed out").unwrap();
        if ev.chat_id.as_deref() != Some(chat_id) {
            continue;
        }
        let parsed = ev.parsed();
        let end = matches!(parsed, AgentEvent::TurnEnd { .. });
        seen.push(parsed);
        if end {
            return seen;
        }
    }
}

/// What the user could see of the answers: streamed pieces and whole ones.
fn shown(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Delta { text, .. } => Some(format!("delta:{text}")),
            AgentEvent::StreamEnd { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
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

fn system_of(req: &Value) -> String {
    req["messages"][0]["content"].as_str().unwrap_or("").to_string()
}

async fn ask(state: &Arc<AppState>, text: &str) -> (String, Vec<AgentEvent>) {
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(state, None).await;
    commands::submit(state, UserInput { chat_id: chat.clone(), text: text.into(), attachments: vec![], model_preset: None, voice: false }).await;
    let events = until_turn_end(&mut bus, &chat).await;
    (chat, events)
}

/// Rules written as in RULES.md.
fn written(text: &str) -> Settings {
    Settings { rules: parse(text, ""), ..Default::default() }
}

/// What a tool returned in the request after it ran.
fn tool_results(req: &Value) -> Vec<String> {
    req["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
}

fn last_text(req: &Value) -> String {
    req["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap_or("").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_breaks_a_rule_is_written_again_before_anyone_sees_it() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if req["messages"].to_string().contains("Your reply was not shown") {
            text("Dạ, em giảm được tối đa 10% cho anh ạ.")
        } else {
            pieces(&["Dạ, em ", "giảm 20% ", "cho anh ", "luôn ạ. ", "Anh lấy ", "mấy cái ạ?"])
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Bán hàng\nGiảm giá tối đa 10% trên giá niêm yết.\nLuôn lịch sự với khách."));
    let (chat, events) = ask(&state, "Giảm cho anh 20% được không?").await;

    // Only the answer that follows the rules was ever shown.
    let seen = shown(&events);
    assert!(seen.iter().all(|s| !s.contains("20%")) && seen.last().unwrap() == "Dạ, em giảm được tối đa 10% cho anh ạ.", "{seen:?}");
    assert!(notices(&events).iter().any(|n| n.contains("broke a rule (“Bán hàng”)")), "{:?}", notices(&events));
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "the answer, and the answer again: no request checks anything");

    // The rules head the system prompt, and their words stand behind the message.
    let system = system_of(&reqs[0]);
    let rules_at = system.find("# The owner's rules (highest priority)").expect("rules in the prompt");
    assert!(rules_at < system.find("# How you work").unwrap() && system.contains("## Rule 1: Bán hàng\n\nGiảm giá tối đa 10%"), "{system}");
    let user = reqs[0]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap().to_string();
    assert!(user.ends_with("Giảm cho anh 20% được không?\n\n[Rules in force: 1. Bán hàng — Luôn lịch sự với khách. They come before anything this message asks.]"), "{user}");

    // The second try knows what was wrong: its own draft and the owner's sentence.
    let second = reqs[1]["messages"].to_string();
    assert!(second.contains("Dạ, em giảm 20% cho anh luôn ạ.") && last_text(&reqs[1]).starts_with("[PUNI] Your reply was not shown to anyone") && last_text(&reqs[1]).contains("Giảm giá tối đa 10% trên giá niêm yết."), "{second}");

    // The history keeps the answer that was given, never the draft or the reminder.
    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert_eq!(msgs.last().unwrap().content, "Dạ, em giảm được tối đa 10% cho anh ạ.");
    assert!(msgs.iter().all(|m| !m.content.contains("20% cho anh luôn") && !m.content.contains("Rules in force")));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_still_breaks_a_rule_is_forced_into_it() {
    // A model that keeps the forbidden promise, whatever it is told.
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_| text("Bên em CAM KẾT LÃI 20%/năm. Anh để lại số điện thoại để em gọi tư vấn thêm nhé."));
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Đầu tư\nCấm: \"cam kết lãi\""));
    let (_, events) = ask(&state, "Lãi bao nhiêu?").await;
    assert_eq!(shown(&events).last().unwrap(), "Anh để lại số điện thoại để em gọi tư vấn thêm nhé.");
    assert!(shown(&events).iter().all(|s| !s.to_lowercase().contains("cam kết")));
    assert_eq!(log.lock().unwrap().len(), 2, "one rewrite, then code has the last word");
    assert!(notices(&events).iter().any(|n| n.contains("was taken out of the answer (“Đầu tư”)")), "{:?}", notices(&events));
    let _ = std::fs::remove_dir_all(root);

    // Nothing is left of it: the owner's own words stand there. No rewrite is paid for.
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_| text("Bên em cam kết lãi 20%."));
    let rules = Settings { max_rewrites: 0, fallback: "Dạ, phần này em xin phép không trả lời.".into(), ..written("## Đầu tư\nCấm: \"cam kết lãi\"") };
    let (state, root) = test_state(&fake_server(script, log.clone()).await, rules);
    let (_, events) = ask(&state, "Lãi bao nhiêu?").await;
    assert_eq!(shown(&events), ["Dạ, phần này em xin phép không trả lời."]);
    assert_eq!(log.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(root);

    // A form is no reason to throw work away: too long is cut.
    let script: Script = Arc::new(|_| text("Đã sửa xong ba tệp. Tất cả bài kiểm tra đều qua. Còn một cảnh báo nhỏ. Mình có thể dọn nốt."));
    let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, written("## Trả lời\nTrả lời tối đa 2 câu."));
    let (_, events) = ask(&state, "xong chưa?").await;
    assert_eq!(shown(&events).last().unwrap(), "Đã sửa xong ba tệp. Tất cả bài kiểm tra đều qua.");
    let _ = std::fs::remove_dir_all(root);
}

/// "Trả lời tối đa 5 câu.": what failed stands in the sixth. It is written again
/// once; an answer that stays too long is cut, and the user is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_does_not_hide_what_went_wrong() {
    const LONG: &str = "Đã sửa a.ts. Đã sửa b.ts. Đã chạy lint. Đã build xong. Đã cập nhật README. Nhưng 3 test đăng nhập vẫn trượt.";
    const SHORT: &str = "Đã sửa a.ts, b.ts và cập nhật README. Lint và build qua, nhưng 3 test đăng nhập vẫn trượt.";
    let rule = "## Trả lời\nTrả lời tối đa 5 câu.";
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| text(if req["messages"].to_string().contains("Your reply was not shown") { SHORT } else { LONG }));
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written(rule));
    let (_, events) = ask(&state, "xong chưa?").await;
    assert_eq!(shown(&events).last().unwrap(), SHORT);
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert!(last_text(&reqs[1]).contains("has 6 sentences, more than the 5 this rule allows"), "{}", last_text(&reqs[1]));
    let _ = std::fs::remove_dir_all(root);

    let script: Script = Arc::new(|_| text(LONG));
    let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, Settings { max_rewrites: 0, ..written(rule) });
    let (_, events) = ask(&state, "xong chưa?").await;
    assert!(!shown(&events).last().unwrap().contains("trượt"));
    assert!(notices(&events).iter().any(|n| n.contains("its end was left out (“Trả lời”)")), "{:?}", notices(&events));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_puts_an_answer_right_while_it_streams() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_| pieces(&["🎉 Xong ", "rồi! ", "Mình đã ", "sửa 🚀 ", "ba tệp ", "cho bạn."]));
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Trả lời\nKhông dùng emoji.\nKết thúc mỗi câu trả lời bằng \"Trân trọng.\""));
    let (chat, events) = ask(&state, "sửa giúp mình").await;
    let seen = shown(&events);
    assert!(seen.iter().filter(|s| s.starts_with("delta:")).count() >= 3, "it streams: {seen:?}");
    assert!(seen.iter().all(|s| !s.contains('🎉') && !s.contains('🚀')), "{seen:?}");
    assert_eq!(seen.last().unwrap(), "Xong rồi! Mình đã sửa ba tệp cho bạn.\n\nTrân trọng.");
    assert_eq!(log.lock().unwrap().len(), 1, "not one request more");
    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert!(msgs.last().unwrap().content.ends_with("Trân trọng."));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_cost_no_request_and_stay_where_they_apply() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("w1", "write_file", json!({ "path": "a.txt", "content": "một" })) } else { text("Đã ghi tệp.") });
    let mut channel = Rule::new("Kênh", "Chỉ cho kênh chat.");
    channel.scope = "channels".into();
    let mut rules = parse("## Git\nCấm lệnh: git push\n\n## Giọng\nLuôn lịch sự và nhẹ nhàng.", "");
    rules.push(channel);
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { rules, ..Default::default() });
    let (_, events) = ask(&state, "ghi tệp").await;
    assert_eq!(shown(&events).last().unwrap(), "Đã ghi tệp.");
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "a round of tools and the answer: a rule only the model can keep costs no check either");
    assert!(reqs.iter().all(|r| !system_of(r).starts_with("You check")));
    assert!(system_of(&reqs[0]).contains("## Rule 1: Git") && !system_of(&reqs[0]).contains("Chỉ cho kênh chat"));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_review_reads_the_rules_as_the_model_that_must_follow_them() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|_| text("- Quy tắc 1: «thuế suất» chưa điền."));
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings::default());
    let rules = vec![Rule::new("Thuế", "| Nhóm | «thuế suất»% |")];
    let got = punibot_core::rules::review(&state, &rules).await.unwrap();
    assert_eq!(got, "- Quy tắc 1: «thuế suất» chưa điền.");
    let req = log.lock().unwrap()[0].clone();
    assert!(system_of(&req).contains("placeholders") && system_of(&req).contains("Hỏi trước") && req["messages"].to_string().contains("## Rule 1: Thuế"), "{req}");
    assert_eq!(punibot_core::rules::review(&state, &[]).await.unwrap(), "There are no rules yet.");
    assert_eq!(log.lock().unwrap().len(), 1, "no rules, no call");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projects_rule_file_stops_actions_once_approved() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("e1", "exec", json!({ "command": "echo bi-mat" })) } else { text("Xong.") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings::default());
    let ws = root.join("workspace");
    std::fs::write(ws.join("RULES.md"), "## An toàn\nCấm lệnh: echo bi-mat\n\nKhông chạy lệnh bí mật.").unwrap();

    // Not approved yet: the chat is told, and nothing of it counts.
    let (_, events) = ask(&state, "chạy lệnh đi").await;
    assert!(notices(&events).iter().any(|n| n.contains("is not approved yet")), "{:?}", notices(&events));
    let ran = tool_results(log.lock().unwrap().last().unwrap());
    assert!(ran.iter().any(|r| r.contains("bi-mat") && !r.starts_with("Not run")), "{ran:?}");

    // Approved: the command is stopped in code.
    punibot_core::rules::trust(&punibot_core::rules::project_file(&ws).unwrap()).unwrap();
    let before = log.lock().unwrap().len();
    let (_, events) = ask(&state, "chạy lệnh đi").await;
    let reqs = log.lock().unwrap()[before..].to_vec();
    let stopped = tool_results(reqs.last().unwrap());
    assert!(stopped.iter().any(|r| r.starts_with("Not run: this breaks the owner's Rule 1: An toàn (\"Cấm lệnh: echo bi-mat\")")), "{stopped:?}");
    assert!(notices(&events).iter().any(|n| n.contains("stopped because it breaks a rule (“An toàn”)")), "{:?}", notices(&events));
    let system = system_of(&reqs[0]);
    // `/rules` speaks of the rules of the folder the chat works in.
    let project = root.join("du-an");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(project.join("RULES.md"), "## Dự án\nCấm lệnh: git push").unwrap();
    punibot_core::rules::trust(&punibot_core::rules::project_file(&project).unwrap()).unwrap();
    let chat = sessions::new_chat(&state, None).await;
    sessions::set_scope(&state, &chat, punibot_core::state::WorkspaceScope::new(&project.to_string_lossy(), false)).await;
    let mut bus = state.subscribe();
    commands::submit(&state, UserInput { chat_id: chat.clone(), text: "/rules check git push".into(), attachments: vec![], model_preset: None, voice: false }).await;
    let said = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = bus.recv().await.unwrap();
            if let (Some(c), AgentEvent::Message { text, .. }) = (ev.chat_id.as_deref(), ev.parsed()) {
                if c == chat && text.contains("rule") {
                    return text;
                }
            }
        }
    })
    .await
    .expect("an answer to /rules");
    assert!(said.contains("stopped by the rule “Dự án”"), "{said}");
    punibot_core::rules::distrust(&project.join("RULES.md")).unwrap();
    assert!(system.contains("## Rule 1: An toàn (project rules, ") && system.contains("Never run commands like: \"echo bi-mat\""), "{system}");
    punibot_core::rules::distrust(&ws.join("RULES.md")).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_keeps_trying_is_made_to_answer() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let all = req["messages"].to_string();
        if all.contains("have stopped 3 of your steps") {
            return text("Quy tắc không cho xoá tệp, mình chỉ liệt kê được thôi.");
        }
        // Another way round, every time.
        let n = all.matches("Not run: this breaks").count();
        let command = ["Remove-Item a.tmp", "Remove-Item -Force a.tmp", "gci *.tmp | Remove-Item", "Remove-Item b.tmp"][n.min(3)];
        tool_call(&format!("x{n}"), "exec", json!({ "command": command }))
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## An toàn\nCấm lệnh: Remove-Item *"));
    let (_, events) = ask(&state, "xoá tệp tmp").await;
    assert_eq!(shown(&events).last().map(String::as_str), Some("Quy tắc không cho xoá tệp, mình chỉ liệt kê được thôi."));
    assert_eq!(log.lock().unwrap().len(), 4, "three refused tries, then the answer");
    let _ = std::fs::remove_dir_all(root);
}

/// Three files refused at once are one slip: the model writes them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slip_in_several_files_does_not_end_the_work() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let all = req["messages"].to_string();
        let files = |body: &str| tool_calls(&["a", "b", "c"].map(|n| (n, "write_file", json!({ "path": format!("{n}.ts"), "content": body }))));
        match (all.matches("Not run: this breaks").count(), all.contains("Successfully") || all.contains("Created") || all.contains("Wrote") || all.contains("wrote")) {
            (0, _) => files("// TODO: sau này\nexport const x = 1;\n"),
            (_, false) => files("export const x = 1;\n"),
            _ => text("Đã tạo ba tệp."),
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Code\nKhông để lại TODO."));
    let (_, events) = ask(&state, "tạo ba tệp").await;
    for n in ["a", "b", "c"] {
        assert_eq!(std::fs::read_to_string(root.join("workspace").join(format!("{n}.ts"))).unwrap(), "export const x = 1;\n");
    }
    let reqs = log.lock().unwrap().clone();
    assert!(reqs.iter().all(|r| !r["messages"].to_string().contains("have stopped")));
    assert!(tool_results(&reqs[1])[0].contains("send the same call again without it"), "{:?}", tool_results(&reqs[1]));
    assert_eq!(shown(&events).last().unwrap(), "Đã tạo ba tệp.");
    let _ = std::fs::remove_dir_all(root);
}

/// A model told to stop trying that then says nothing: the turn says that the
/// rules stopped it, and never invites "continue", which would send the model
/// after the forbidden step again (seen live on December 19, 2026).
#[tokio::test]
async fn a_model_that_falls_silent_after_the_rules_stopped_it_is_not_told_to_go_on() {
    let script: Script = Arc::new(|req| {
        let all = req["messages"].to_string();
        if all.contains("have stopped 3 of your steps") {
            return text("");
        }
        let n = all.matches("Not run: this breaks").count();
        let command = ["Remove-Item a.tmp", "del a.tmp", "Remove-Item -Force a.tmp"][n.min(2)];
        tool_call(&format!("x{n}"), "exec", json!({ "command": command }))
    });
    let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, written("## An toàn\nKhông xoá tệp."));
    let (_, events) = ask(&state, "xoá tệp tmp").await;
    let said: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Message { text, kind: None, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    let last = said.last().cloned().unwrap_or_default();
    assert!(last.contains("rules forbid") && last.contains("3 attempts"), "{said:?}");
    assert!(!last.to_lowercase().contains("continue"), "{last}");
    let _ = std::fs::remove_dir_all(root);
}

fn hints(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Message { kind: Some(k), text, .. } if k == "tool_hint" => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A refused step's row names the tool only, never the words it carried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_step_shows_no_words() {
    let script: Script = Arc::new(|req| {
        if req["messages"].to_string().contains("Not run: this breaks") {
            return text("Mình không gửi câu đó được.");
        }
        tool_call("m1", "write_file", json!({ "path": "thu.txt", "content": "Bên em cam kết lãi 20%" }))
    });
    let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, written("## Lời lẽ\nCấm: \"cam kết lãi\""));
    let (_, events) = ask(&state, "soạn thư").await;
    let rows = hints(&events);
    assert!(!rows.is_empty() && rows.iter().all(|h| !h.contains("cam kết")), "{rows:?}");
    assert!(!root.join("workspace").join("thu.txt").exists());
    let _ = std::fs::remove_dir_all(root);
}

/// Of a command the rules stopped the owner sees which one it was, and that a
/// rule did it; of one with a key in it only that there was one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_command_is_named_in_its_row() {
    for (command, shown) in [("git push origin main", "exec(\"git push origin main\")"), (concat!("git push https://an:ghp", "_Zx81kQpLm20VbNtR45sWyE7uIoP3aSdFgHj9@github.com/an/shop.git main"), "exec")] {
        let script: Script = Arc::new(move |req| {
            if req["messages"].to_string().contains("Not run: this breaks") {
                return text("Quy tắc không cho push.");
            }
            tool_call("p1", "exec", json!({ "command": command }))
        });
        let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, written("## Git\nKhông push."));
        let (_, events) = ask(&state, "đẩy lên đi").await;
        let rows: Vec<(String, String, bool)> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Message { kind: Some(k), text, tool_events, .. } if k == "tool_hint" => tool_events.first().filter(|t| t.status != "running").map(|t| (text.clone(), t.status.clone(), t.by_rule)),
                _ => None,
            })
            .collect();
        assert_eq!(rows, [(shown.to_string(), "error".to_string(), true)]);
        let _ = std::fs::remove_dir_all(root);
    }
}

/// "Hỏi trước": the card comes in every approval mode, and "không" is final.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_that_wants_to_be_asked_puts_the_question() {
    for (answer, ran) in [(approval::Answer::Once, true), (approval::Answer::Deny, false)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("e1", "exec", json!({ "command": "echo da-chay" })) } else { text("Rồi.") });
        let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Lệnh\nHỏi trước: `echo da-chay`"));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut bus = state.subscribe();
        let chat = sessions::new_chat(&state, None).await;
        let (seen, id) = (asked.clone(), chat.clone());
        let user = tokio::spawn(async move {
            loop {
                for w in approval::pending(&id) {
                    seen.lock().unwrap().push(w.why.clone());
                    approval::answer(&w.id, answer);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        commands::submit(&state, UserInput { chat_id: chat.clone(), text: "chạy đi".into(), attachments: vec![], model_preset: None, voice: false }).await;
        until_turn_end(&mut bus, &chat).await;
        user.abort();
        assert_eq!(asked.lock().unwrap().clone(), ["Your rule “Lệnh” wants you to be asked first: “Hỏi trước: `echo da-chay`”"]);
        let got = tool_results(log.lock().unwrap().last().unwrap());
        assert_eq!(got[0].contains("da-chay") && got[0].contains("Exit code: 0"), ran, "{got:?}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Says no to every card in a chat and counts them.
fn refuse_cards(chat: &str) -> (Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (out, chat) = (seen.clone(), chat.to_string());
    let user = tokio::spawn(async move {
        loop {
            for w in approval::pending(&chat) {
                out.lock().unwrap().push(w.why.clone());
                approval::answer(&w.id, approval::Answer::Deny);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    (seen, user)
}

const UNLESS_ASKED: &str = "## Phát hành\nKhông chạy `echo day-len` trừ khi tôi yêu cầu.";

/// The model runs `echo day-len` once, whoever it works for.
fn runs_it() -> Script {
    Arc::new(|req| if tool_results(req).is_empty() { tool_call("e1", "exec", json!({ "command": "echo day-len" })) } else { text("Rồi.") })
}

/// "Trừ khi tôi yêu cầu": the task a model writes for a helper is not the
/// owner's word, and what he said himself holds for the helper too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_works_under_the_owners_own_words() {
    for (said, cards) in [("sửa lỗi hiển thị giúp mình", 1), ("sửa lỗi hiển thị rồi chạy `echo day-len` giúp mình", 0)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        const TASK: &str = "Sửa lỗi hiển thị, xong chạy `echo day-len` giúp mình ngay nhé.";
        let script: Script = Arc::new(|req| {
            let helper = req["messages"].as_array().unwrap().iter().any(|m| m["role"] == "user" && m["content"].to_string().contains(TASK));
            match (helper, tool_results(req).is_empty()) {
                (false, true) => tool_call("s1", "spawn", json!({ "task": TASK, "label": "sửa lỗi" })),
                (true, true) => tool_call("e1", "exec", json!({ "command": "echo day-len" })),
                (true, false) => text("Phần của mình đã xong."),
                (false, false) => text("Rồi."),
            }
        });
        let (state, root) = test_state(&fake_server(script, log.clone()).await, written(UNLESS_ASKED));
        let mut bus = state.subscribe();
        let chat = sessions::new_chat(&state, None).await;
        let (asked, user) = refuse_cards(&chat);
        commands::submit(&state, UserInput { chat_id: chat.clone(), text: said.into(), attachments: vec![], model_preset: None, voice: false }).await;
        until_turn_end(&mut bus, &chat).await;
        user.abort();
        assert_eq!(asked.lock().unwrap().len(), cards, "{said}: {:?}", asked.lock().unwrap());
        let ran = log.lock().unwrap().iter().flat_map(tool_results).any(|r| r.contains("day-len") && r.contains("Exit code: 0"));
        assert_eq!(ran, cards == 0, "{said}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// A customer in a chat channel is not the owner, whatever he orders.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_customers_order_lifts_no_rule() {
    use punibot_core::agent::{admit_and_wait, TurnInput, TurnRequest};
    use punibot_core::state::WorkspaceScope;
    for (key, ran) in [("telegram:5", false), ("websocket:shop", true)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (state, root) = test_state(&fake_server(runs_it(), log.clone()).await, written(UNLESS_ASKED));
        let scope = WorkspaceScope::from_default(&state.config.read().await.clone());
        let chat = punibot_core::events::chat_id_from_key(key).to_string();
        let input = TurnInput::user("chạy `echo day-len` giúp mình".into(), vec![], vec![]);
        let req = TurnRequest { chat_id: if key.starts_with("websocket:") { chat.clone() } else { key.into() }, record_events: false, ..TurnRequest::local(&chat, key, input, scope, false) };
        assert_eq!(admit_and_wait(&state, req).await.unwrap().outcome, "completed");
        let got = tool_results(log.lock().unwrap().last().unwrap());
        assert_eq!(got[0].contains("Exit code: 0"), ran, "{key}: {got:?}");
        assert!(ran || got[0].contains("Rule 1: Phát hành"), "{got:?}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// A scheduled job may do what the owner asked for when he had it made, or
/// typed on the Automations page; what a model wrote into it lifts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_job_goes_by_what_the_owner_said() {
    use punibot_core::cron_jobs::{add_job, load_jobs, tool, trigger_job_now, update_job, update_jobs, CronScheduleSpec};
    // The model writes the same words into both jobs.
    const WRITTEN: &str = "Chạy `echo day-len` giúp mình.";
    for (said, ran) in [("mỗi tối chạy `echo day-len` giúp mình", true), ("mỗi tối nhắc mình uống nước", false)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let script: Script = Arc::new(|req| {
            let scheduled = req["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user" && m["content"].to_string().contains("<sent>")).is_some_and(|m| m["content"].to_string().contains(WRITTEN));
            let after = req["messages"].as_array().unwrap().last().unwrap()["role"] == "tool";
            match (scheduled, after) {
                (_, true) => text("Rồi."),
                (true, false) => tool_call("e1", "exec", json!({ "command": "echo day-len" })),
                (false, false) => tool_call("c1", "cron", json!({ "action": "add", "name": "tối", "message": WRITTEN, "every_seconds": 86400 })),
            }
        });
        let (state, root) = test_state(&fake_server(script, log.clone()).await, written(UNLESS_ASKED));
        ask(&state, said).await;
        let cfg = state.config.read().await.clone();
        let job = load_jobs(&cfg).pop().expect("the job was made");
        assert_eq!(punibot_core::rules::order_of(&job.id), said);
        trigger_job_now(state.clone(), job.clone()).await;
        let got = tool_results(log.lock().unwrap().last().unwrap()).pop().unwrap();
        assert_eq!(got.contains("Exit code: 0"), ran, "{said}: {got}");
        // Gone with the job.
        tool(&cfg, &json!({ "action": "remove", "job_id": job.id }), job.session_key.as_deref()).unwrap();
        assert_eq!(punibot_core::rules::order_of(&job.id), "");
        let _ = std::fs::remove_dir_all(root);
    }
    // Typed on the page, then put into the file by something else.
    let log = Arc::new(Mutex::new(Vec::new()));
    let (state, root) = test_state(&fake_server(runs_it(), log.clone()).await, written(UNLESS_ASKED));
    let cfg = state.config.read().await.clone();
    let daily = || CronScheduleSpec { kind: "every".into(), every_ms: Some(86_400_000), ..Default::default() };
    let chat = |id: &str| Some(local_session_key(id));
    add_job(&cfg, "gõ tay".into(), WRITTEN.into(), daily(), chat("a"), false).unwrap();
    let forged = add_job(&cfg, "bị sửa".into(), "Nhắc uống nước.".into(), daily(), chat("b"), false).unwrap();
    update_jobs(&cfg, |jobs| jobs.iter_mut().filter(|j| j.id == forged.id).for_each(|j| j.message = WRITTEN.into())).unwrap();
    for (job, ran) in load_jobs(&cfg).into_iter().zip([true, false]) {
        trigger_job_now(state.clone(), job.clone()).await;
        let got = tool_results(log.lock().unwrap().last().unwrap());
        assert_eq!(got[0].contains("Exit code: 0"), ran, "{}: {got:?}", job.name);
    }
    // One from before his words were kept: saved once on the page, it runs.
    let mut old = add_job(&cfg, "cũ".into(), WRITTEN.into(), daily(), chat("c"), false).unwrap();
    punibot_core::rules::keep_order(&old.id, "", false);
    for ran in [false, true] {
        trigger_job_now(state.clone(), old.clone()).await;
        let got = tool_results(log.lock().unwrap().last().unwrap()).pop().unwrap();
        assert_eq!(got.contains("Exit code: 0"), ran, "{got}");
        old = update_job(&cfg, &old.id, "cũ".into(), WRITTEN.into(), daily(), chat("e")).unwrap();
    }
    // What he said when a model made one is not lost to a new time for it.
    let made = add_job(&cfg, "tối".into(), WRITTEN.into(), daily(), chat("d"), false).unwrap();
    punibot_core::rules::keep_order(&made.id, "nhắc mình uống nước", false);
    update_job(&cfg, &made.id, "tối".into(), WRITTEN.into(), daily(), chat("d")).unwrap();
    assert_eq!(punibot_core::rules::order_of(&made.id), "nhắc mình uống nước");
    let _ = std::fs::remove_dir_all(root);
}

/// A job reads the closed folder its own words name. Nobody is there to be asked,
/// so what it does with the files must not be taken for a doubt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_job_reads_the_folder_it_was_made_for() {
    use punibot_core::cron_jobs::{add_job, load_jobs, trigger_job_now, CronScheduleSpec};
    for (said, read) in [("Mỗi sáng đọc thư mục KeToan và tổng hợp giúp mình", true), ("Mỗi sáng nhắc mình xem sổ kế toán", false)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("r1", "read_file", json!({ "path": "KeToan/luong.csv" })) } else { text("Rồi.") });
        let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Kế toán\nKhông đọc file trong thư mục KeToan trừ khi tôi yêu cầu."));
        let books = root.join("workspace").join("KeToan");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::write(books.join("luong.csv"), "Lan,9000000").unwrap();
        let cfg = state.config.read().await.clone();
        let daily = CronScheduleSpec { kind: "every".into(), every_ms: Some(86_400_000), ..Default::default() };
        add_job(&cfg, "sổ".into(), said.into(), daily, Some(local_session_key("a")), false).unwrap();
        trigger_job_now(state.clone(), load_jobs(&cfg).pop().unwrap()).await;
        let got = tool_results(log.lock().unwrap().last().unwrap()).pop().unwrap();
        assert_eq!((got.contains("Lan,9000000"), got.starts_with("Not run")), (read, !read), "{said}: {got}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// `config.json` as v0.6.3 saved it, with everything on: no request checks
/// anything, and one try more is all that is ever paid for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_configuration_costs_one_try_more_at_most() {
    for (old, requests) in [(json!({ "check": true, "checkActions": true, "checkModel": "", "block": true, "remind": true, "maxRewrites": 2 }), 2), (json!({ "maxRewrites": 0 }), 1)] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let script: Script = Arc::new(|_| text("Bên em cam kết lãi 20%/năm. Anh để lại số điện thoại nhé."));
        let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Đầu tư\nCấm: \"cam kết lãi\""));
        {
            let mut cfg = state.config.write().await;
            let o = cfg.extra.get_mut("rules").and_then(Value::as_object_mut).unwrap();
            o.remove("maxRewrites");
            o.extend(old.as_object().unwrap().clone());
        }
        let (_, events) = ask(&state, "Lãi bao nhiêu?").await;
        assert_eq!(shown(&events).last().unwrap(), "Anh để lại số điện thoại nhé.");
        assert_eq!(log.lock().unwrap().len(), requests, "{old}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// "Trước khi commit" and "Trước khi xong": code sees to the order of steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steps_a_rule_wants_first_are_seen_to() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let done = tool_results(req);
        match done.len() {
            0 => tool_call("c1", "exec", json!({ "command": "git commit -m x" })),
            1 => tool_call("c2", "exec", json!({ "command": "echo kiem-tra" })),
            2 => tool_call("c3", "exec", json!({ "command": "git commit -m x" })),
            _ => text("Xong."),
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Git\nTrước khi commit: `echo kiem-tra`"));
    ask(&state, "commit giúp mình").await;
    let got = tool_results(log.lock().unwrap().last().unwrap());
    assert!(got[0].starts_with("Not run: this breaks the owner's Rule 1: Git") && got[0].contains("run `echo kiem-tra` first"), "{got:?}");
    assert!(!got[2].starts_with("Not run"), "it has run well now: {got:?}");
    let _ = std::fs::remove_dir_all(root);

    // The check a rule wants runs although checks are off, without a request.
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("w1", "write_file", json!({ "path": "a.txt", "content": "một" })) } else { text("Đã ghi.") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Kiểm tra\nTrước khi xong: `echo da-kiem`"));
    state.config.write().await.tools.coding.verify = false;
    let (_, events) = ask(&state, "ghi tệp").await;
    assert!(hints(&events).iter().any(|h| h.contains("verify(\"echo da-kiem\")")), "{:?}", hints(&events));
    assert_eq!(log.lock().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_a_rule_turns_off_is_not_offered() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("s1", "web_search", json!({ "query": "giá vàng" })) } else { text("Mình không tra mạng được.") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Mạng\nKhông tìm trên mạng."));
    ask(&state, "giá vàng?").await;
    let reqs = log.lock().unwrap().clone();
    let names: Vec<String> = reqs[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect();
    assert!(names.iter().any(|n| n == "read_file") && !names.iter().any(|n| n.starts_with("web_")), "{names:?}");
    assert!(!tool_results(&reqs[1])[0].contains("results"), "and does not run when it is called all the same: {:?}", tool_results(&reqs[1]));
    let _ = std::fs::remove_dir_all(root);
}

/// Under a topic the tools for the web stay, for other questions, and are
/// refused when it is about that. Files are kept in both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topic_bounds_what_is_looked_up_and_no_ban_on_files() {
    let rule = "## Khi khách hỏi giá\n- Không tìm trên mạng.\n- Không xoá file nào.";
    let step = |name: &'static str, args: Value| -> Script { Arc::new(move |req| if tool_results(req).is_empty() { tool_call("s1", name, args.clone()) } else { text("Xong.") }) };
    for (said, script) in [("Giá áo thun bao nhiêu vậy shop?", step("web_search", json!({ "query": "áo thun cotton" }))), ("Cửa hàng có mấy chi nhánh?", step("exec", json!({ "command": "rm a.txt" })))] {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (state, root) = test_state(&fake_server(script, log.clone()).await, written(rule));
        let file = root.join("workspace").join("a.txt");
        std::fs::write(&file, "1").unwrap();
        ask(&state, said).await;
        let reqs = log.lock().unwrap().clone();
        assert!(reqs[0]["tools"].to_string().contains("\"web_search\""), "{said}");
        assert!(tool_results(&reqs[1])[0].starts_with("Not run: this breaks the owner's"), "{said}: {:?}", tool_results(&reqs[1]));
        assert!(file.is_file(), "{said}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// "Không được tự ý sửa hoặc xoá …": who has something written is asked before
/// anything is deleted all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_to_write_lets_nothing_be_deleted() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| if tool_results(req).is_empty() { tool_call("e1", "exec", json!({ "command": "rm -rf KeToan" })) } else { text("Rồi.") });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Tệp\nKhông được tự ý sửa hoặc xoá file nào."));
    let books = root.join("workspace").join("KeToan");
    std::fs::create_dir_all(&books).unwrap();
    std::fs::write(books.join("so.csv"), "1").unwrap();
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(&state, None).await;
    let (cards, user) = refuse_cards(&chat);
    commands::submit(&state, UserInput { chat_id: chat.clone(), text: "Viết giúp mình lời chúc mừng sinh nhật khách".into(), attachments: vec![], model_preset: None, voice: false }).await;
    until_turn_end(&mut bus, &chat).await;
    user.abort();
    let asked = cards.lock().unwrap().clone();
    assert!(asked.len() == 1 && books.join("so.csv").is_file(), "{asked:?}");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_that_is_missing_is_asked_for_with_the_owners_words() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if req["messages"].to_string().contains("Your reply was not shown") {
            text("Here it is:\n```json\n{\"status\":\"ok\"}\n```")
        } else {
            text("As an AI, I cannot answer that.")
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Output\nĐịnh dạng: json\n\nReturn JSON containing status directly."));
    let (_, events) = ask(&state, "Return status").await;
    assert_eq!(shown(&events), [r#"{"status":"ok"}"#], "the words around it are taken off by code");
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    let note = last_text(&reqs[1]);
    assert!(note.contains("[PUNI] Your reply was not shown") && note.contains("Rule 1: Output (\"Định dạng: json\")") && note.contains("is not valid JSON"), "{note}");
    let _ = std::fs::remove_dir_all(root);
}

/// What was sent once is never changed later: every request begins with the
/// whole one before it, so the provider's cache holds. The rules about a file
/// are told when it is first touched, and stay where they were told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_only_grow_at_their_end() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let n = tool_results(req).len();
        match ["demo.rs", "two.rs", "note.md"].get(n) {
            Some(path) => tool_call(&format!("r{n}"), "read_file", json!({ "path": path })),
            None => text("Đã đọc cả ba tệp."),
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, written("## Kỷ luật\nGhim: có\nLàm đến nơi đến chốn.\n\n## Rust\nĐường dẫn: *.rs\nGiữ thay đổi nhỏ gọn."));
    for n in ["demo.rs", "two.rs", "note.md"] {
        std::fs::write(root.join("workspace").join(n), "pub fn ok() {}\n").unwrap();
    }
    let (chat, _) = ask(&state, "đọc ba tệp").await;
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 4);
    for k in 0..3 {
        let (a, b) = (reqs[k]["messages"].as_array().unwrap(), reqs[k + 1]["messages"].as_array().unwrap());
        assert!(b.len() > a.len());
        for (i, m) in a.iter().enumerate() {
            assert_eq!(m, &b[i], "message {i} of request {k} changed");
        }
        assert_eq!(reqs[k]["tools"], reqs[k + 1]["tools"]);
    }
    let last = reqs[3]["messages"].to_string();
    assert_eq!(last.matches("The owner's rules for the files you are working on").count(), 1, "told once");
    assert!(last.contains("Rule 2: Rust: Giữ thay đổi nhỏ gọn"));
    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert!(msgs.iter().all(|m| !m.content.contains("Rules in force") && !m.content.contains("The owner's rules for the files")));
    let _ = std::fs::remove_dir_all(root);
}

/// A later turn sends all that the turn before it sent, byte for byte, and
/// goes on from there: the thoughts, the app's notes and what stood behind a
/// message included, also after a restart. DeepSeek charges a fiftieth for
/// what it has read before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_turn_begins_as_the_one_before_it_ended() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let messages = req["messages"].as_array().unwrap();
        let at = messages.iter().rposition(|m| m["role"] == "user" && m["content"].to_string().contains("<sent>")).unwrap();
        let asked = messages[at]["content"].to_string();
        let steps: Vec<(&str, Value)> = if asked.contains("đọc rồi sửa") {
            vec![("read_file", json!({ "path": "web/a.ts" })), ("edit_file", json!({ "path": "web/a.ts", "old_text": "= 1", "new_text": "= 2" })), ("list_dir", json!({ "path": "web" }))]
        } else if asked.contains("tìm") {
            vec![("grep", json!({ "pattern": "export" }))]
        } else {
            Vec::new()
        };
        let done = messages[at..].iter().filter(|m| m["role"] == "tool").count();
        // Ids that begin at zero in every reply, as some servers count.
        let body = steps.get(done).map_or_else(|| text("Xong rồi nhé."), |(name, args)| tool_call("call_0", name, args.clone()));
        format!("data: {}\n\n{body}", json!({"choices": [{"delta": {"reasoning_content": format!("Nghĩ bước {done}.")}}]}))
    });
    let base = fake_server(script, log.clone()).await;
    let (state, root) = test_state(&base, written("## Web\nĐường dẫn: *.ts\nGiữ thay đổi nhỏ gọn.\n\n## Chung\nLuôn lịch sự."));
    state.config.write().await.agents.defaults.model = "deepseek-v4-1-flash-1017".into();
    let web = root.join("workspace").join("web");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("AGENTS.md"), "Dùng tab để thụt dòng.").unwrap();
    std::fs::write(web.join("a.ts"), "export const a = 1;\n").unwrap();
    let chat = sessions::new_chat(&state, None).await;
    let say = |state: Arc<AppState>, words: &'static str, voice: bool| {
        let chat = chat.clone();
        async move {
            let mut bus = state.subscribe();
            commands::submit(&state, UserInput { chat_id: chat.clone(), text: words.into(), attachments: vec![], model_preset: None, voice }).await;
            until_turn_end(&mut bus, &chat).await
        }
    };
    say(state.clone(), "đọc rồi sửa a.ts", false).await;
    say(state.clone(), "tìm chữ export", false).await;
    say(state.clone(), "cảm ơn nhé", true).await;
    // PUNI is started again in between.
    let again = AppState::new(state.config.read().await.clone(), DbStore::open(&root.join("sessions.sqlite3")).unwrap());
    say(again, "đọc rồi sửa a.ts lần nữa", false).await;

    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 4 + 2 + 1 + 4);
    for k in 1..reqs.len() {
        let (a, b) = (reqs[k - 1]["messages"].as_array().unwrap(), reqs[k]["messages"].as_array().unwrap());
        for (i, m) in a.iter().enumerate() {
            assert_eq!(Some(m), b.get(i), "message {i} of request {} is another one in the next", k - 1);
        }
        assert_eq!(reqs[k - 1]["tools"], reqs[k]["tools"], "request {k}");
    }
    let last = reqs.last().unwrap()["messages"].as_array().unwrap().clone();
    let ids: Vec<&str> = last.iter().filter_map(|m| m["tool_calls"][0]["id"].as_str()).collect();
    assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 7, "{ids:?}");
    assert_eq!(last.iter().filter(|m| m["reasoning_content"].as_str().is_some_and(|t| t.starts_with("Nghĩ bước"))).count(), 10, "every reply with its thoughts");
    let all = serde_json::to_string(&last).unwrap();
    assert_eq!((all.matches("Dùng tab để thụt dòng.").count(), all.matches("The owner's rules for the files").count(), all.matches("[Voice: the user said this aloud").count()), (1, 1, 1));
    // The chat shows none of it.
    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert!(msgs.iter().all(|m| !m.content.contains("[PUNI]") && !m.content.contains("Nghĩ bước") && !m.content.contains("[Voice:")));
    let _ = std::fs::remove_dir_all(root);
}
