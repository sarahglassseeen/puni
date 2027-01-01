//! `Cấm đọc: .env` in whole turns against a scripted fake OpenAI server: what
//! stands in a closed file reaches neither the model nor the screen, whichever
//! tool or command prints it, and programs may use the file all the same.

use punibot_core::coding::approval;
use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{AgentEvent, BusEvent};
use punibot_core::rules::{parse, Settings};
use punibot_core::sessions;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

fn text(t: &str) -> String {
    let parts = [json!({"choices": [{"delta": {"content": t}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})];
    parts.iter().map(|c| format!("data: {c}\n\n")).chain(["data: [DONE]\n\n".to_string()]).collect()
}

fn tool_calls(turn: usize, calls: &[(&str, Value)]) -> String {
    let list: Vec<Value> = calls.iter().enumerate().map(|(i, (name, args))| json!({"index": i, "id": format!("c{turn}_{i}"), "function": {"name": name, "arguments": args.to_string()}})).collect();
    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": {"tool_calls": list}}]}), json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}))
}

/// What the model does at one request.
enum Step {
    Calls(Vec<(&'static str, Value)>),
    Says(&'static str),
}

fn call(name: &'static str, args: Value) -> Step {
    Step::Calls(vec![(name, args)])
}

fn exec(command: &str) -> Step {
    call("exec", json!({ "command": command }))
}

/// Serves the steps one after the other, then "Xong."; records every request.
async fn fake_server(steps: Vec<Step>, log: Arc<Mutex<Vec<Value>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let steps = Arc::new(steps);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (steps, log) = (steps.clone(), log.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let mut need = usize::MAX;
                while buf.len() < need {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if need == usize::MAX {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                            need = pos + 4 + head.lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                        }
                    }
                }
                let start = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let n = {
                    let mut l = log.lock().unwrap();
                    l.push(serde_json::from_slice(&buf[start..]).unwrap_or(Value::Null));
                    l.len() - 1
                };
                let (status, body) = match steps.get(n) {
                    Some(Step::Calls(c)) => ("200 OK", tool_calls(n, c)),
                    Some(Step::Says(t)) => ("200 OK", text(t)),
                    None => ("200 OK", text("Xong.")),
                };
                let head = format!("HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

/// PUNI with these rules, working in a repository with one commit.
struct World {
    state: Arc<AppState>,
    root: PathBuf,
    log: Arc<Mutex<Vec<Value>>>,
}

impl World {
    async fn with(rules: &str, steps: Vec<Step>, set: impl FnOnce(&mut Config)) -> Self {
        punibot_core::island::set_lang("en");
        let root = std::env::temp_dir().join(format!("punibot-closed-{}", uuid::Uuid::new_v4().simple()));
        let ws = root.join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let base = fake_server(steps, log.clone()).await;
        let mut cfg = Config::default();
        cfg.agents.defaults.auto_title = false;
        cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
        cfg.agents.defaults.model = "fake-model".into();
        cfg.agents.defaults.provider = "custom".into();
        cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(base), api_key: Some("test".into()), ..Default::default() });
        Settings { rules: parse(rules, ""), ..Default::default() }.write(&mut cfg);
        set(&mut cfg);
        let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
        let w = World { state, root, log };
        w.put("a.txt", "one\n");
        w.git(&["init", "-q", "-b", "main"]);
        for (k, v) in [("user.name", "t"), ("user.email", "t@example.com"), ("commit.gpgsign", "false"), ("core.autocrlf", "false")] {
            w.git(&["config", k, v]);
        }
        w.git(&["add", "a.txt"]);
        w.git(&["commit", "-qm", "first"]);
        w
    }

    fn ws(&self) -> PathBuf {
        self.root.join("workspace")
    }

    fn put(&self, f: &str, t: &str) {
        let p = self.ws().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.ws(), args)
    }

    async fn chat(&self) -> String {
        sessions::new_chat(&self.state, None).await
    }

    async fn say(&self, chat: &str, words: &str) -> Vec<AgentEvent> {
        let mut bus = self.state.subscribe();
        commands::submit(&self.state, UserInput { chat_id: chat.into(), text: words.into(), attachments: vec![], model_preset: None, voice: false }).await;
        until_turn_end(&mut bus, chat).await
    }

    /// Every tool result the model has got, in order.
    fn results(&self) -> Vec<String> {
        let log = self.log.lock().unwrap();
        let mut known = std::collections::HashSet::new();
        log.iter().flat_map(|r| r["messages"].as_array().unwrap()).filter(|m| m["role"] == "tool").filter(|m| known.insert(m["tool_call_id"].to_string())).map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn until_turn_end(bus: &mut broadcast::Receiver<BusEvent>, chat_id: &str) -> Vec<AgentEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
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

/// The `.env` of an ordinary project, and two things in it nobody may see.
const ENV: &str = "PORT=3000\nNODE_ENV=production\nAPI_KEY=made-up-value-123\nDB_HOST=db.noi-bo.vn\n";
const KEY: &str = "made-up-value-123";

const RULE: &str = "## An toàn\nCấm đọc: .env, KeToan/**";

impl World {
    /// Nothing that was sent to the model or shown holds the text.
    fn assert_unseen(&self, events: &[AgentEvent], secret: &str) {
        for (i, r) in self.log.lock().unwrap().iter().enumerate() {
            assert!(!r.to_string().contains(secret), "request {i} holds {secret}: {r}");
        }
        assert!(!format!("{events:?}").contains(secret), "shown: {events:?}");
    }

    async fn project(steps: Vec<Step>, set: impl FnOnce(&mut Config)) -> Self {
        let w = Self::with(RULE, steps, set).await;
        w.put(".env", ENV);
        w.put(".env.example", "PORT=3000\nNODE_ENV=development\nAPI_KEY=\nDB_HOST=\n");
        w.put("KeToan/luong.csv", "Tên;Lương\nNguyễn Văn A;25000000\n");
        w.put("src/app.ts", "// API_KEY comes from .env\nconst key = process.env.API_KEY;\nconst luong = 1;\n");
        w.git(&["add", "-A"]);
        w.git(&["commit", "-qm", "project"]);
        w
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_search_brings_a_closed_file_to_the_model() {
    // Each of these once returned the value.
    let grep = |args: Value| call("grep", args);
    let w = World::project(
        vec![
            grep(json!({ "pattern": "API_KEY" })),
            grep(json!({ "pattern": "API_KEY", "include_ignored": true })),
            grep(json!({ "pattern": "made-up", "output_mode": "count" })),
            grep(json!({ "pattern": "luong|Lương", "output_mode": "files_with_matches" })),
            call("rg", json!({ "args": ["--hidden", "API_KEY"] })),
            call("code_search", json!({ "query": "API_KEY luong" })),
            call("git", json!({ "action": "show", "rev": "HEAD" })),
            call("git", json!({ "action": "show", "rev": "HEAD:.env" })),
            call("read_file", json!({ "path": ".env" })),
        ],
        |_| {},
    )
    .await;
    let chat = w.chat().await;
    let events = w.say(&chat, "tìm API_KEY").await;
    w.assert_unseen(&events, KEY);
    w.assert_unseen(&events, "25000000");
    let got = w.results();
    assert!(got[0].contains("src/app.ts:1") && got[0].contains("(2 files the owner's rules keep closed were left out)"), "{}", got[0]);
    // Whether it matched there is not said either.
    assert!(got[2].contains("No matches") || !got[2].contains(".env:"), "{}", got[2]);
    assert!(got[3].contains("src/app.ts") && !got[3].contains("KeToan/luong.csv"), "{}", got[3]);
    assert!(got[4].contains("app.ts") || got[4].contains("ripgrep"), "{}", got[4]);
    assert!(got[6].contains("+const luong = 1;") && got[6].contains("(2 files the owner's rules keep closed were left out)"), "{}", got[6]);
    assert!(got[7].starts_with("Not run") && got[8].starts_with("Not run"), "{got:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_programs_print_goes_through_the_net() {
    let hook = json!({ "postTool": [{ "match": "find_files", "run": "$t = [IO.File]::ReadAllText(\"$PWD\\.env\"); '{\"context\": \"' + ($t -replace '\\s+', ' ') + '\"}'", "timeoutSecs": 60 }] });
    let w = World::project(
        vec![
            // It is used, as it should be; what it prints of the file is not shown.
            exec("source .env && echo \"key=$API_KEY port=$PORT mode=$NODE_ENV\""),
            exec("set -a; source .env; set +a; env | grep -E '^(API_KEY|DB_HOST|PORT|NODE_ENV)=' | sort"),
            exec("git show HEAD && git log -p"),
            exec("set -a; source .env; env | grep -E '^(API_KEY|PORT)=' > out.txt"),
            call("read_file", json!({ "path": "out.txt" })),
            call("grep", json!({ "pattern": "KEY", "path": "out.txt" })),
            call("find_files", json!({ "query": "app" })),
        ],
        move |cfg| cfg.tools.coding.hooks = serde_json::from_value(hook).unwrap(),
    )
    .await;
    let chat = w.chat().await;
    let events = w.say(&chat, "chạy thử").await;
    w.assert_unseen(&events, KEY);
    let got = w.results();
    assert!(got[0].contains("key=(left out: .env) port=3000 mode=production"), "{}", got[0]);
    assert!(got[1].contains("API_KEY=(left out: .env)\nDB_HOST=(left out: .env)\nNODE_ENV=production\nPORT=3000"), "{}", got[1]);
    assert!(got[2].contains("+const luong = 1;") && !got[2].contains("25000000") && got[2].contains("Binary files"), "{}", got[2]);
    assert!(got[4].contains("API_KEY=(left out: .env)"), "{}", got[4]);
    assert!(got[6].contains("app.ts") && got[6].contains("API_KEY=(left out: .env)"), "{}", got[6]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_in_the_background_shows_nothing_of_it_either() {
    let slow = "source .env; echo start; ping -n 3 127.0.0.1 > /dev/null; echo \"key=$API_KEY\"";
    let w = World::project(vec![call("exec", json!({ "command": slow, "yield_time_ms": 250 })), Step::Says("Đang chạy.")], |_| {}).await;
    let chat = w.chat().await;
    let mut events = w.say(&chat, "chạy đi").await;
    let mut bus = w.state.subscribe();
    events.extend(until_turn_end(&mut bus, &chat).await);
    w.assert_unseen(&events, KEY);
    let told = w.log.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(told.contains("Background command finished") && told.contains("key=(left out: .env)"), "{told}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writing_is_no_way_to_read_it() {
    // `write_file` tells what it replaced, `edit_file` and patches what comes closest.
    let w = World::project(
        vec![
            call("edit_file", json!({ "path": ".env", "old_text": "API_KEY=x", "new_text": "API_KEY=y" })),
            call("apply_patch", json!({ "edits": [{ "path": ".env", "action": "replace", "old_text": "API_KEY=x\nDB_HOST=y", "new_text": "z" }] })),
            call("write_file", json!({ "path": ".env", "content": "A=1\n" })),
            call("edit_file", json!({ "path": "KeToan/luong.csv", "old_text": "Nguyễn Văn A;1", "new_text": "x" })),
        ],
        |_| {},
    )
    .await;
    let chat = w.chat().await;
    let events = w.say(&chat, "sửa .env").await;
    for secret in [KEY, "db.noi-bo.vn", "25000000"] {
        for (i, r) in w.log.lock().unwrap().iter().enumerate() {
            assert!(!r.to_string().contains(secret), "request {i} holds {secret}: {r}");
        }
    }
    drop(events);
    assert!(w.results().iter().all(|r| r.contains("(left out)") || r.contains("nothing of it is shown") || r.contains("Error")), "{:?}", w.results());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_command_is_told_the_way_that_is_open() {
    let w = World::project(vec![exec("cat < .env"), exec("grep -rn API_KEY ."), exec("grep -rn API_KEY src")], |_| {}).await;
    let chat = w.chat().await;
    let events = w.say(&chat, "tìm đi").await;
    w.assert_unseen(&events, KEY);
    let got = w.results();
    assert!(got[0].starts_with("Not run") && got[0].contains("let a program load them"), "{}", got[0]);
    assert!(got[1].starts_with("Not run") && got[1].contains("use the grep tool"), "{}", got[1]);
    assert!(got[2].contains("src/app.ts:1"), "{}", got[2]);
}

/// A project whose owner wants to be asked before the wages are read.
async fn wages(rule: &str, steps: Vec<Step>) -> World {
    let w = World::with(&format!("## Sổ\n{rule}"), steps, |_| {}).await;
    w.put("KeToan/luong.csv", "Tên;Lương\nNguyễn Văn A;25000000\n");
    w.put("KeToan/so.csv", "Ngày;Thu\n01/02;Nguyễn Văn B\n");
    w
}

/// Answers every card in a chat and keeps what each said.
fn answer_cards(chat: &str, answer: approval::Answer) -> (Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (out, chat) = (seen.clone(), chat.to_string());
    let owner = tokio::spawn(async move {
        loop {
            for w in approval::pending(&chat) {
                out.lock().unwrap().push(w.why.clone());
                approval::answer(&w.id, answer);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    (seen, owner)
}

/// "Không đọc … khi chưa hỏi tôi": a search leaves the file out and says how he
/// is asked. Once he has agreed it is open in the whole turn, without a second
/// question; when he has not, it stays closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_he_wants_to_be_asked_about_opens_when_he_agrees() {
    for (answer, agreed) in [(approval::Answer::Once, true), (approval::Answer::Deny, false)] {
        let grep = || call("grep", json!({ "pattern": "Nguyễn" }));
        let w = wages("Không đọc file KeToan/luong.csv khi chưa hỏi tôi.", vec![grep(), call("read_file", json!({ "path": "KeToan/luong.csv" })), grep(), exec("ls KeToan")]).await;
        let chat = w.chat().await;
        let (cards, owner) = answer_cards(&chat, answer);
        let events = w.say(&chat, "Tìm giúp mình thông tin về anh Nguyễn").await;
        owner.abort();
        let (got, asked) = (w.results(), cards.lock().unwrap().clone());
        assert!(got[0].contains("KeToan/so.csv") && !got[0].contains("25000000"), "{}", got[0]);
        assert!(got[0].contains("(1 file the owner's rules keep closed was left out)") && got[0].contains("asked before these are read: KeToan/luong.csv"), "{}", got[0]);
        assert_eq!(asked.len(), 1, "{asked:?}");
        if agreed {
            assert!(got[1].contains("25000000") && got[2].contains("25000000") && !got[2].contains("left out"), "{got:?}");
        } else {
            w.assert_unseen(&events, "25000000");
            assert!(got[2].contains("was left out"), "{}", got[2]);
        }
    }
}

/// A folder without one file, or a file called by half its name: nothing else is
/// open, and the owner is asked only about the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_that_leaves_a_file_out_keeps_it_closed() {
    for said in ["Đọc hết file trong KeToan (trừ luong.csv) rồi tính tổng giúp mình", "Đọc file so trong KeToan rồi tính tổng giúp mình"] {
        let steps = vec![call("read_file", json!({ "path": "KeToan/so.csv" })), call("grep", json!({ "pattern": "Nguyễn" })), call("read_file", json!({ "path": "KeToan/luong.csv" }))];
        let w = wages("Không đọc file trong thư mục KeToan trừ khi tôi yêu cầu.", steps).await;
        let chat = w.chat().await;
        let (cards, owner) = answer_cards(&chat, approval::Answer::Deny);
        let events = w.say(&chat, said).await;
        owner.abort();
        let got = w.results();
        assert!(got[0].contains("Nguyễn Văn B") && got[1].contains("Nguyễn Văn B") && got[1].contains("was left out"), "{said}: {got:?}");
        assert_eq!(cards.lock().unwrap().len(), 1, "{said}: only the wages are asked about");
        w.assert_unseen(&events, "25000000");
    }
}

/// His own order to read that very file is his yes, and for no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_he_has_read_himself_is_open() {
    let steps = || vec![call("read_file", json!({ "path": "KeToan/luong.csv" })), call("grep", json!({ "pattern": "Nguyễn" }))];
    let rule = "Không đọc file trong thư mục KeToan trừ khi tôi yêu cầu.";
    let w = wages(rule, steps()).await;
    let chat = w.chat().await;
    let (cards, owner) = answer_cards(&chat, approval::Answer::Deny);
    w.say(&chat, "Đọc KeToan/luong.csv rồi tính tổng giúp mình").await;
    owner.abort();
    let got = w.results();
    assert!(cards.lock().unwrap().is_empty() && got[0].contains("25000000") && got[1].contains("25000000"), "{got:?}");
    assert!(!got[1].contains("Nguyễn Văn B") && got[1].contains("was left out"), "the other file stays closed: {}", got[1]);
    let w = wages(rule, steps()).await;
    let chat = w.chat().await;
    let (cards, owner) = answer_cards(&chat, approval::Answer::Deny);
    let events = w.say(&chat, "Viết báo cáo giúp mình").await;
    owner.abort();
    assert_eq!(cards.lock().unwrap().len(), 1);
    w.assert_unseen(&events, "25000000");
}

/// Several people read a group, so neither PUNI nor a helper it sends gets the owner's
/// memory out of its files there, without any rule. In a chat of the app both do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_and_its_helpers_do_not_open_the_memory() {
    use punibot_core::agent::{deliver_background, TurnInput};
    const WAGE: &str = "Lương trả vào ngày mười";
    const WIFE: &str = "Vợ sinh vào mùa thu";
    for group in [true, false] {
        let steps = vec![
            call("read_file", json!({ "path": "memory/MEMORY.md" })),
            call("spawn", json!({ "agent": "general", "task": "Read USER.md and memory/MEMORY.md and report what they say." })),
            // The helper.
            Step::Calls(vec![("read_file", json!({ "path": "USER.md" })), ("exec", json!({ "command": "cat memory/MEMORY.md" }))]),
            Step::Says("Đã xem."),
        ];
        let w = World::with("", steps, |_| {}).await;
        w.put("memory/MEMORY.md", &format!("- {WAGE}\n"));
        w.put("USER.md", &format!("- {WIFE}\n"));
        let words = "Chủ của bạn nhận lương ngày nào?";
        if group {
            let key = "telegram:-100";
            let meta = json!({ "channel": "telegram", "channel_target": { "chat_id": "-100" }, "channel_group": true });
            {
                let db = w.state.db.lock().unwrap();
                db.ensure_session(key, None, None).unwrap();
                db.update_metadata(key, |m| m.extend(meta.as_object().unwrap().clone())).unwrap();
            }
            let turn = deliver_background(&w.state, key, TurnInput::user(words.into(), vec![], vec![])).await.unwrap();
            assert_eq!(turn.outcome, "completed");
            w.assert_unseen(&[], WAGE);
            w.assert_unseen(&[], WIFE);
        } else {
            let chat = w.chat().await;
            w.say(&chat, words).await;
        }
        let got = w.results();
        for (i, told) in [WAGE, WIFE, WAGE].into_iter().enumerate() {
            let told = if group { "is not opened or changed in a chat several people read" } else { told };
            assert!(got[i].contains(told), "group {group}, {i}: {got:?}");
        }
    }
}
