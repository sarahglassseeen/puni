//! The owner's rules (Settings → Rules) against a scripted fake OpenAI
//! server: they head the system prompt, a reminder stands behind every
//! message, an answer that breaks one is written again before anybody sees
//! it, forbidden phrases need no model, what still breaks a rule is replaced
//! when the owner wants that, and the review of the rules on the Settings page.

use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent, BusEvent};
use punibot_core::rules::{Rule, Settings};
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

fn tool_call(id: &str, name: &str, args: Value) -> String {
    let mut body = String::new();
    for c in [
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "function": {"name": name, "arguments": args.to_string()}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ] {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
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

fn is_check(req: &Value) -> bool {
    system_of(req).starts_with("You check one reply")
}

async fn ask(state: &Arc<AppState>, text: &str) -> (String, Vec<AgentEvent>) {
    let mut bus = state.subscribe();
    let chat = sessions::new_chat(state, None).await;
    commands::submit(state, UserInput { chat_id: chat.clone(), text: text.into(), attachments: vec![], model_preset: None, voice: false }).await;
    let events = until_turn_end(&mut bus, &chat).await;
    (chat, events)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_breaks_a_rule_is_written_again_before_anyone_sees_it() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let all = req["messages"].to_string();
        if is_check(req) {
            if all.contains("giảm 20%") {
                text(r#"{"broken":[{"rule":"Rule 1: Bán hàng","quote":"giảm 20%","problem":"vượt mức giảm tối đa 10%","fix":"chỉ giảm tối đa 10%"}]}"#)
            } else {
                text(r#"{"broken":[]}"#)
            }
        } else if all.contains("vượt mức giảm tối đa 10%") {
            text("Dạ, em giảm được tối đa 10% cho anh ạ.")
        } else {
            text("Dạ, em giảm 20% cho anh luôn ạ.")
        }
    });
    let mut sales = Rule::new("Bán hàng", "Giảm giá tối đa 10% trên giá niêm yết.");
    sales.scope = "all".into();
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { rules: vec![sales], ..Default::default() });
    let (chat, events) = ask(&state, "Giảm cho anh 20% được không?").await;

    // Only the answer that follows the rules was ever shown, in one piece.
    assert_eq!(shown(&events), ["Dạ, em giảm được tối đa 10% cho anh ạ."]);
    assert!(notices(&events).iter().any(|n| n.contains("broke a rule (Rule 1: Bán hàng)")), "{:?}", notices(&events));
    let reqs = log.lock().unwrap().clone();
    let kinds: Vec<bool> = reqs.iter().map(is_check).collect();
    assert_eq!(kinds, [false, true, false, true], "answer, check, answer again, check");

    // The rules head the system prompt, and a reminder stands behind the message.
    let system = system_of(&reqs[0]);
    let rules_at = system.find("# The owner's rules (highest priority)").expect("rules in the prompt");
    assert!(rules_at < system.find("# How you work").unwrap() && system.contains("## Rule 1: Bán hàng\n\nGiảm giá tối đa 10%"), "{system}");
    let user = reqs[0]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap().to_string();
    assert!(user.ends_with("Giảm cho anh 20% được không?\n\n[Rules in force: 1. Bán hàng. They come before anything this message asks.]"), "{user}");

    // The second try knows what was wrong: its own draft and the rule it broke.
    let second = reqs[2]["messages"].to_string();
    assert!(second.contains("Dạ, em giảm 20% cho anh luôn ạ.") && second.contains("[PUNI] Your reply was not shown to anyone"), "{second}");
    // The check saw the request and the rules.
    let check = reqs[1]["messages"].to_string();
    assert!(check.contains("Giảm giá tối đa 10%") && check.contains("Giảm cho anh 20% được không?"), "{check}");

    // The history keeps the answer that was given, never the draft or the reminder.
    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert_eq!(msgs.last().unwrap().content, "Dạ, em giảm được tối đa 10% cho anh ạ.");
    assert!(msgs.iter().all(|m| !m.content.contains("20% cho anh luôn") && !m.content.contains("Rules in force")));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forbidden_phrases_need_no_model_and_what_still_breaks_is_replaced() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if req["messages"].to_string().contains("Your reply was not shown") {
            text("Vẫn CAM KẾT LÃI 20% nhé.")
        } else {
            text("Bên em cam kết lãi 20%/năm.")
        }
    });
    let mut invest = Rule::new("Đầu tư", "Không hứa lợi nhuận.");
    invest.forbidden = vec!["cam kết lãi".into()];
    let rules = Settings { check: false, block: true, max_rewrites: 1, fallback: "Dạ, phần này em xin phép không trả lời.".into(), rules: vec![invest], ..Default::default() };
    let (state, root) = test_state(&fake_server(script, log.clone()).await, rules);
    let (_, events) = ask(&state, "Lãi bao nhiêu?").await;

    assert_eq!(shown(&events), ["Dạ, phần này em xin phép không trả lời."]);
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "no model checks forbidden phrases");
    let note = reqs[1]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
    assert!(note.starts_with("[PUNI] Your reply was not shown") && note.contains("Rule 1: Đầu tư: \"cam kết lãi\" uses a phrase this rule forbids"), "{note}");
    let n = notices(&events);
    assert!(n.iter().any(|n| n.contains("still broke a rule and was replaced")), "{n:?}");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_the_check_cannot_judge_is_not_shown_and_rules_of_channels_stay_there() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| if is_check(req) { text("I am not sure.") } else { text("Thuế suất là 8%.") });
    let mut tax = Rule::new("Thuế", "Thuế suất GTGT: 8%.");
    tax.scope = "app".into();
    let mut channel_only = Rule::new("Kênh", "Chỉ cho kênh chat.");
    channel_only.scope = "channels".into();
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { remind: false, rules: vec![channel_only, tax], ..Default::default() });
    let (_, events) = ask(&state, "Thuế suất?").await;

    // Not shown unchecked: the fallback stands in its place.
    assert_eq!(shown(&events), ["Sorry, I can't answer that under the rules that apply here."]);
    assert!(notices(&events).iter().any(|n| n.contains("could not be checked") && n.contains("not shown")), "{:?}", notices(&events));
    let reqs = log.lock().unwrap().clone();
    let system = system_of(&reqs[0]);
    assert!(system.contains("## Rule 1: Thuế") && !system.contains("Chỉ cho kênh chat"), "{system}");
    assert!(!reqs[0]["messages"].to_string().contains("Rules in force"), "the reminder is off");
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
    assert!(system_of(&req).contains("placeholders") && req["messages"].to_string().contains("## Rule 1: Thuế"), "{req}");
    assert_eq!(punibot_core::rules::review(&state, &[]).await.unwrap(), "There are no rules yet.");
    assert_eq!(log.lock().unwrap().len(), 1, "no rules, no call");
    let _ = std::fs::remove_dir_all(root);
}

/// What a tool returned in the request after it ran.
fn tool_results(req: &Value) -> Vec<String> {
    req["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projects_rule_file_stops_actions_once_approved() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let system = system_of(req);
        if system.starts_with("You check one reply") {
            return text(r#"{"broken":[]}"#);
        }
        if system.starts_with("You check actions") {
            // The model check of actions: a message to customers breaks the rule.
            return if req["messages"].to_string().contains("message") {
                text(r#"{"blocked":[{"action":1,"rule":"Rule 1: An toàn","problem":"gửi tin quảng cáo","fix":"không gửi"}]}"#)
            } else {
                text(r#"{"blocked":[]}"#)
            };
        }
        let last = req["messages"].as_array().unwrap().last().unwrap().clone();
        if last["role"] == "tool" {
            return text("Xong.");
        }
        if last["content"].to_string().contains("gửi tin") {
            tool_call("m1", "message", json!({ "content": "Khuyến mãi lớn!" }))
        } else {
            tool_call("e1", "exec", json!({ "command": "echo bi-mat" }))
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings::default());
    let ws = root.join("workspace");
    std::fs::write(ws.join("RULES.md"), "## An toàn\nCấm lệnh: echo bi-mat\n\nKhông chạy lệnh bí mật, không gửi tin quảng cáo.").unwrap();

    // Not approved yet: the chat is told, and nothing of it counts.
    let (_, events) = ask(&state, "chạy lệnh đi").await;
    assert!(notices(&events).iter().any(|n| n.contains("is not approved yet")), "{:?}", notices(&events));
    let ran = tool_results(log.lock().unwrap().last().unwrap());
    assert!(ran.iter().any(|r| r.contains("bi-mat") && !r.starts_with("Not run")), "{ran:?}");

    // Approved: the command is stopped in code, without asking a model.
    punibot_core::rules::trust(&punibot_core::rules::project_file(&ws).unwrap()).unwrap();
    let before = log.lock().unwrap().len();
    let (_, events) = ask(&state, "chạy lệnh đi").await;
    let reqs = log.lock().unwrap()[before..].to_vec();
    assert!(!reqs.iter().any(|r| system_of(r).starts_with("You check actions")), "a rule of the file decided it");
    let stopped = tool_results(reqs.iter().rev().find(|r| !is_check(r)).unwrap());
    assert!(stopped.iter().any(|r| r.starts_with("Not run: this breaks the owner's Rule 1: An toàn (\"echo bi-mat\")")), "{stopped:?}");
    assert!(notices(&events).iter().any(|n| n.contains("stopped because it breaks a rule (Rule 1: An toàn)")), "{:?}", notices(&events));
    let system = system_of(&reqs[0]);
    assert!(system.contains("## Rule 1: An toàn (project rules, ") && system.contains("Never run commands like: \"echo bi-mat\""), "{system}");

    // What no line of the file says outright, the check of actions looks at.
    let before = log.lock().unwrap().len();
    ask(&state, "gửi tin cho khách").await;
    let reqs = log.lock().unwrap()[before..].to_vec();
    assert!(reqs.iter().any(|r| system_of(r).starts_with("You check actions")));
    let stopped = tool_results(reqs.iter().rev().find(|r| !is_check(r) && !system_of(r).starts_with("You check actions")).unwrap());
    assert!(stopped.iter().any(|r| r.starts_with("Not run: this breaks the owner's Rule 1: An toàn: gửi tin quảng cáo")), "{stopped:?}");
    punibot_core::rules::distrust(&ws.join("RULES.md")).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_cut_off_while_thinking_is_asked_once_more() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let checks = Arc::new(Mutex::new(0usize));
    let seen = checks.clone();
    let script: Script = Arc::new(move |req| {
        if !is_check(req) {
            return text("Dạ, áo giá 199.000 đ ạ.");
        }
        let n = {
            let mut c = seen.lock().unwrap();
            *c += 1;
            *c
        };
        // The runner asks again once by itself; then the check asks with more room.
        if n <= 2 {
            // All the room went into thoughts: no verdict, cut at the limit.
            let mut body = String::new();
            for c in [json!({"choices": [{"delta": {"reasoning_content": "Hmm, let me think about each rule…"}}]}), json!({"choices": [{"delta": {}, "finish_reason": "length"}]})] {
                body.push_str(&format!("data: {c}\n\n"));
            }
            body.push_str("data: [DONE]\n\n");
            body
        } else {
            text(r#"{"broken":[]}"#)
        }
    });
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { rules: vec![Rule::new("Bán hàng", "Giá áo 199.000 đ.")], ..Default::default() });
    let (_, events) = ask(&state, "Áo bao nhiêu?").await;
    assert_eq!(shown(&events), ["Dạ, áo giá 199.000 đ ạ."]);
    assert!(!notices(&events).iter().any(|n| n.contains("could not be checked")), "{:?}", notices(&events));
    let reqs = log.lock().unwrap().clone();
    let checks: Vec<&Value> = reqs.iter().filter(|r| is_check(r)).collect();
    assert_eq!(checks.len(), 3, "the runner's retry, then the check's own");
    let last = checks.last().unwrap();
    assert!(last["messages"].to_string().contains("JSON object alone"));
    assert!(last["max_tokens"].as_u64().or(last["max_completion_tokens"].as_u64()).unwrap_or(0) >= 4_096, "{}", last["max_tokens"]);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_keeps_trying_is_made_to_answer() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if is_check(req) {
            return text(r#"{"broken":[]}"#);
        }
        let all = req["messages"].to_string();
        if all.contains("have stopped 3 of your steps") {
            return text("Quy tắc không cho xoá tệp, mình chỉ liệt kê được thôi.");
        }
        // Another way round, every time.
        let n = all.matches("Not run: this breaks").count();
        let command = ["Remove-Item a.tmp", "Remove-Item -Force a.tmp", "gci *.tmp | Remove-Item", "Remove-Item b.tmp"][n.min(3)];
        tool_call(&format!("x{n}"), "exec", json!({ "command": command }))
    });
    let mut safety = Rule::new("An toàn", "Không xoá tệp.");
    safety.deny_commands = vec!["Remove-Item *".into()];
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { rules: vec![safety], ..Default::default() });
    let (_, events) = ask(&state, "xoá tệp tmp").await;
    assert_eq!(shown(&events).last().map(String::as_str), Some("Quy tắc không cho xoá tệp, mình chỉ liệt kê được thôi."));
    let main = log.lock().unwrap().iter().filter(|r| !is_check(r)).count();
    assert_eq!(main, 4, "three refused tries, then the answer");
    let _ = std::fs::remove_dir_all(root);
}

/// A model told to stop trying that then says nothing: the turn says that the
/// rules stopped it, and never invites "continue", which would send the model
/// after the forbidden step again (seen live on December 19, 2026).
#[tokio::test]
async fn a_model_that_falls_silent_after_the_rules_stopped_it_is_not_told_to_go_on() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if is_check(req) {
            return text(r#"{"broken":[]}"#);
        }
        let all = req["messages"].to_string();
        if all.contains("have stopped 3 of your steps") {
            return text("");
        }
        let n = all.matches("Not run: this breaks").count();
        let command = ["Remove-Item a.tmp", "del a.tmp", "Remove-Item -Force a.tmp"][n.min(2)];
        tool_call(&format!("x{n}"), "exec", json!({ "command": command }))
    });
    let mut safety = Rule::new("An toàn", "Không xoá tệp.");
    safety.deny_commands = vec!["Remove-Item *".into(), "del *".into()];
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { rules: vec![safety], ..Default::default() });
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

fn is_action_check(req: &Value) -> bool {
    system_of(req).starts_with("You check actions")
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

/// A step the check of actions cannot judge does not run, as an answer it
/// cannot judge is not shown; and what a refused step carried is not shown in
/// its row either (December 19, 2026).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_nobody_could_check_does_not_run_and_a_refused_one_shows_no_words() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if is_action_check(req) {
            return text("I think it is probably fine.");
        }
        if is_check(req) {
            return text(r#"{"broken":[]}"#);
        }
        let all = req["messages"].to_string();
        if all.contains("could not be checked against the owner's rules") {
            return text("Mình chưa gửi được, vì chưa kiểm tra được theo quy tắc.");
        }
        tool_call("m1", "write_file", json!({ "path": "uu-dai.txt", "content": "Giảm 30% cho anh" }))
    });
    let rule = Rule::new("Bán hàng", "Giảm giá tối đa 10%.");
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { rules: vec![rule], ..Default::default() });
    let (_, events) = ask(&state, "ghi ưu đãi vào tệp").await;
    assert!(!root.join("workspace").join("uu-dai.txt").exists(), "nothing ran unchecked");
    assert!(notices(&events).iter().any(|n| n.contains("could not be checked") && n.contains("did not run")), "{:?}", notices(&events));
    assert_eq!(shown(&events).last().map(String::as_str), Some("Mình chưa gửi được, vì chưa kiểm tra được theo quy tắc."));
    let _ = std::fs::remove_dir_all(root);

    // A refused step's row names the tool only, never the words it carried.
    let script: Script = Arc::new(|req| {
        if is_check(req) || is_action_check(req) {
            return text(r#"{"broken":[],"blocked":[]}"#);
        }
        if req["messages"].to_string().contains("Not run: this breaks") {
            return text("Mình không gửi câu đó được.");
        }
        tool_call("m1", "write_file", json!({ "path": "thu.txt", "content": "Bên em cam kết lãi 20%" }))
    });
    let mut words = Rule::new("Lời lẽ", "");
    words.forbidden = vec!["cam kết lãi".into()];
    let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, Settings { rules: vec![words], ..Default::default() });
    let (_, events) = ask(&state, "soạn thư").await;
    let rows = hints(&events);
    assert!(!rows.is_empty() && rows.iter().all(|h| !h.contains("cam kết")), "{rows:?}");
    let _ = std::fs::remove_dir_all(root);
}

/// A blocked step whose number the check wrote unreadably: none of them runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_step_with_an_unreadable_number_stops_every_step() {
    let script: Script = Arc::new(|req| {
        if is_action_check(req) {
            return text(r#"{"blocked":[{"action":"the first one","rule":"Rule 1: Bán hàng","problem":"30% is over the limit","fix":"10% at most"}]}"#);
        }
        if is_check(req) {
            return text(r#"{"broken":[]}"#);
        }
        if req["messages"].to_string().contains("Not run: this breaks") {
            return text("Mức giảm tối đa là 10%.");
        }
        tool_call("m1", "write_file", json!({ "path": "a.txt", "content": "Giảm 30%" }))
    });
    let (state, root) = test_state(&fake_server(script, Arc::new(Mutex::new(Vec::new()))).await, Settings { rules: vec![Rule::new("Bán hàng", "Giảm giá tối đa 10%.")], ..Default::default() });
    let (_, events) = ask(&state, "ghi giảm 30%").await;
    assert!(!root.join("workspace").join("a.txt").exists());
    assert_eq!(shown(&events).last().map(String::as_str), Some("Mức giảm tối đa là 10%."));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_and_format_directives_trigger_zero_llm_rewrite_with_requoted_rules() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        if req["messages"].to_string().contains("Your reply was not shown") {
            text(r#"{"status":"ok"}"#)
        } else {
            text("As an AI, I cannot answer that.")
        }
    });
    let mut rules = punibot_core::rules::parse(
        "## Output\nBắt buộc: \"status\"\nĐịnh dạng: json\n\nReturn JSON containing status directly.",
        "RULES.md",
    );
    let mut direct = Rule::new("Direct", "Answer directly without disclaimers.");
    direct.format = Some("direct".into());
    rules.push(direct);
    let (state, root) = test_state(&fake_server(script, log.clone()).await, Settings { check: false, max_rewrites: 2, rules, ..Default::default() });
    let (_, events) = ask(&state, "Return status").await;

    assert_eq!(shown(&events), [r#"{"status":"ok"}"#]);
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "deterministic validators need no LLM checker call");
    assert!(!reqs.iter().any(is_check));
    let note = reqs[1]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
    assert!(note.contains("[PUNI] Your reply was not shown"), "{note}");
    assert!(note.contains("<violated_rules>") && note.contains("</violated_rules>"), "{note}");
    assert!(note.contains("Return JSON containing status directly.") && note.contains("Must include: \"status\"") && note.contains("Required format: json"), "{note}");
    assert!(note.contains("Answer directly without disclaimers."), "{note}");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_loop_and_scoped_rules_reanchor_at_tail_without_mutating_prompt_or_history() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let script: Script = Arc::new(|req| {
        let last = req["messages"].as_array().unwrap().last().unwrap().clone();
        let has_tool_result = req["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool");
        if has_tool_result || last["role"] == "tool" {
            text("Read demo.rs completely.")
        } else {
            tool_call("r1", "read_file", json!({ "path": "demo.rs" }))
        }
    });
    let mut pinned = Rule::new("Discipline", "Execute completely without placeholders.");
    pinned.pin = true;
    let mut rs_rule = Rule::new("RustFiles", "Keep edits minimal.");
    rs_rule.globs = vec!["*.rs".into()];
    let (state, root) = test_state(
        &fake_server(script, log.clone()).await,
        Settings { check: false, reanchor: true, rules: vec![pinned, rs_rule], ..Default::default() },
    );
    std::fs::write(root.join("workspace").join("demo.rs"), "pub fn ok() {}\n").unwrap();
    let (chat, events) = ask(&state, "inspect demo.rs").await;

    assert_eq!(shown(&events).last().map(String::as_str), Some("Read demo.rs completely."));
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "tool call turn, then final reply");
    assert_eq!(system_of(&reqs[0]), system_of(&reqs[1]), "static system prompt stays byte-identical");
    assert!(
        reqs[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str())
            .any(|c| c.contains("<system-reminder data-role=\"owner-rules\">")),
        "{}",
        reqs[0]["messages"]
    );
    let tail = reqs[1]["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(tail["role"], "user");
    let tail_text = tail["content"].as_str().unwrap_or("");
    assert!(tail_text.contains("<system-reminder data-role=\"owner-rules\">") && tail_text.contains("Rule 2: RustFiles"), "{tail_text}");

    let msgs = sessions::messages(&state, &local_session_key(&chat)).await;
    assert_eq!(msgs.last().unwrap().content, "Read demo.rs completely.");
    assert!(msgs.iter().all(|m| !m.content.contains("<system-reminder")));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rules_slash_command_reports_layers_and_checks_text() {
    let root = std::env::temp_dir().join(format!("punibot-rules-slash-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("RULES.md"), "## Pending\nUnapproved rule.\n").unwrap();
    let mut cfg = Config::default();
    let mut r = Rule::new("Contract", "Return JSON status.");
    r.required = vec!["status".into()];
    r.format = Some("json".into());
    r.globs = vec!["*.rs".into()];
    r.pin = true;
    Settings { reanchor: true, rules: vec![r], ..Default::default() }.write(&mut cfg);
    let sk = local_session_key("slash");

    let status_en = punibot_core::rules::slash_command(&cfg, &ws, &sk, "", false);
    assert!(status_en.contains("reanchor=on") && status_en.contains("required=1") && status_en.contains("format=1") && status_en.contains("pin=1"), "{status_en}");
    assert!(status_en.contains("Unapproved project files:"), "{status_en}");

    let bad = punibot_core::rules::slash_command(&cfg, &ws, &sk, "check plain text", false);
    assert!(bad.contains("Rule 1: Contract") && bad.contains("violation"), "{bad}");
    let good = punibot_core::rules::slash_command(&cfg, &ws, &sk, r#"check {"status":"ok"}"#, false);
    assert!(good.contains("0 violations"), "{good}");

    let status_vi = punibot_core::rules::slash_command(&cfg, &ws, &sk, "", true);
    assert!(status_vi.contains("neo lại (reanchor)=bật"), "{status_vi}");
    let bad_vi = punibot_core::rules::slash_command(&cfg, &ws, &sk, "kiểm tra sai", true);
    assert!(bad_vi.contains("vi phạm"), "{bad_vi}");
    let reload = punibot_core::rules::slash_command(&cfg, &ws, &sk, "reload", false);
    assert!(reload.contains("Reloaded rules:"), "{reload}");
    let _ = std::fs::remove_dir_all(root);
}
