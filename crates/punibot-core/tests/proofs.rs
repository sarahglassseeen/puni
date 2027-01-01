//! Checks a rule of the owner wants before a commit or before work is done,
//! and calls judged at the moment they run: whole turns against a scripted
//! fake OpenAI server, with real files, commands and Git.

use punibot_core::agent::{deliver_background, InputOrigin, TurnInput};
use punibot_core::coding::approval;
use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent, BusEvent};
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
    /// The provider refuses the request.
    Fails,
}

fn call(name: &'static str, args: Value) -> Step {
    Step::Calls(vec![(name, args)])
}

fn exec(command: &str) -> Step {
    call("exec", json!({ "command": command }))
}

fn write(path: &str, content: &str) -> (&'static str, Value) {
    ("write_file", json!({ "path": path, "content": content }))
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
                    Some(Step::Fails) => ("401 Unauthorized", json!({"error": {"message": "invalid api key"}}).to_string()),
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
    async fn new(rules: &str, steps: Vec<Step>) -> Self {
        Self::with(rules, steps, |_| {}).await
    }

    async fn with(rules: &str, steps: Vec<Step>, set: impl FnOnce(&mut Config)) -> Self {
        punibot_core::island::set_lang("en");
        let root = std::env::temp_dir().join(format!("punibot-proofs-{}", uuid::Uuid::new_v4().simple()));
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

    fn commits(&self) -> usize {
        self.git(&["rev-list", "--count", "HEAD"]).trim().parse().unwrap()
    }

    async fn chat(&self) -> String {
        sessions::new_chat(&self.state, None).await
    }

    async fn say(&self, chat: &str, words: &str) -> Turn {
        let mut bus = self.state.subscribe();
        commands::submit(&self.state, UserInput { chat_id: chat.into(), text: words.into(), attachments: vec![], model_preset: None, voice: false }).await;
        Turn(until_turn_end(&mut bus, chat).await)
    }

    fn requests(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    /// Every tool result the model has got, in order.
    fn results(&self) -> Vec<String> {
        let log = self.log.lock().unwrap();
        let mut known = std::collections::HashSet::new();
        log.iter().flat_map(|r| r["messages"].as_array().unwrap()).filter(|m| m["role"] == "tool").filter(|m| known.insert(m["tool_call_id"].to_string())).map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
    }

    fn refused(&self) -> Vec<bool> {
        self.results().iter().map(|r| r.starts_with("Not run: this breaks the owner's ")).collect()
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

struct Turn(Vec<AgentEvent>);

impl Turn {
    fn of(&self, wanted: &str) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Message { kind: Some(k), text, .. } if k == wanted => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn notices(&self) -> Vec<String> {
        self.of("notice")
    }

    /// Checks PUNI ran itself, each once.
    fn checks(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Message { kind: Some(k), text, tool_events, .. } if k == "tool_hint" && text.starts_with("verify(") && tool_events.iter().any(|t| t.status != "running") => Some(text.trim_start_matches("verify(\"").trim_end_matches("\")").to_string()),
                _ => None,
            })
            .collect()
    }
}

// ------------------------------------------------------------ before a commit

/// Work for a helper.
const HELP: &str = "Write one more text file into the working folder with a shell command and report its name.";

/// A check that finds something as long as a.txt says "one".
const RULE: &str = "## Git\nTrước khi commit: `git grep one`";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_goes_through_only_when_the_check_has_seen_the_files() {
    let w = World::new(
        RULE,
        vec![
            exec("git commit --allow-empty -m a"),
            exec("git grep one"),
            // In one reply: judged when it runs, not when it was sent.
            Step::Calls(vec![write("b.txt", "x"), ("exec", json!({ "command": "git add -A && git commit -m b" }))]),
            Step::Says("Chưa commit được."),
            exec("git grep one"),
            exec("git add -A"),
            exec("git commit -m c"),
            // A shell edit of a file nobody has read.
            exec("echo bug >> a.txt"),
            exec("git add -A && git commit -m d"),
            Step::Says("Chưa commit được."),
            // A masked run counts for nothing.
            exec("git grep one; echo done"),
            exec("git add -A && git commit -m e"),
            exec("git grep one && git add -A && git commit -m f"),
        ],
    )
    .await;
    let chat = w.chat().await;
    let first = w.say(&chat, "commit giúp mình").await;
    assert_eq!(w.refused(), [true, false, false, true], "{:?}", w.results());
    assert!(w.results()[0].contains("run `git grep one` first") && w.results()[0].contains("`git grep one && git commit …`"), "{}", w.results()[0]);
    assert_eq!(first.notices().len(), 2, "one notice for each refused step: {:?}", first.notices());
    assert_eq!(w.commits(), 1);
    w.say(&chat, "làm tiếp").await;
    assert_eq!(w.refused()[4..], [false, false, false, false, true], "staging takes nothing back, an edit does: {:?}", w.results());
    assert_eq!(w.commits(), 2);
    w.say(&chat, "làm tiếp").await;
    assert_eq!(w.refused()[9..], [false, true, false], "{:?}", w.results());
    assert!(w.results()[10].contains("does not show whether it passed"), "{}", w.results()[10]);
    assert_eq!(w.commits(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_helper_or_the_owner_changed_has_to_be_checked_too() {
    let w = World::new(
        RULE,
        vec![
            exec("git grep one"),
            call("spawn", json!({ "task": HELP, "agent": "general" })),
            // (The helper's.)
            exec("echo bug > b.txt"),
            Step::Says("Written."),
            exec("git add -A && git commit -m x"),
            Step::Says("Chưa được."),
            exec("git grep one"),
            Step::Says("Đạt."),
            exec("git add -A && git commit -m y"),
        ],
    )
    .await;
    let chat = w.chat().await;
    w.say(&chat, "nhờ trợ lý").await;
    assert_eq!((w.refused().last(), w.commits()), (Some(&true), 1), "{:?}", w.results());
    w.say(&chat, "chạy kiểm tra").await;
    // Between two messages the owner edits a file: that has not been checked.
    w.put("a.txt", "one\ntwo\n");
    w.say(&chat, "commit đi").await;
    assert_eq!((w.refused().last(), w.commits()), (Some(&true), 1), "{:?}", w.results());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_of_the_last_message_still_counts() {
    // "Run the tests", then "now commit".
    let w = World::new(RULE, vec![call("write_file", write("b.txt", "x").1), exec("git grep one"), Step::Says("Đạt."), exec("git add -A && git commit -m x")]).await;
    let chat = w.chat().await;
    w.say(&chat, "chạy kiểm tra").await;
    let turn = w.say(&chat, "commit đi").await;
    assert_eq!((w.commits(), turn.notices().len()), (2, 0), "{:?}", w.results());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_that_ends_in_the_background_counts() {
    // The automatic message brings the result.
    let slow = "ping -n 3 127.0.0.1";
    let w = World::new(&format!("## Git\nTrước khi commit: `{slow}`"), vec![call("exec", json!({ "command": slow, "yield_time_ms": 250 })), Step::Says("Đang chạy."), exec("git commit --allow-empty -m x")]).await;
    let chat = w.chat().await;
    w.say(&chat, "kiểm tra rồi commit").await;
    let mut bus = w.state.subscribe();
    until_turn_end(&mut bus, &chat).await;
    assert!(w.results()[0].contains("Process running."), "{:?}", w.results());
    assert_eq!((w.refused(), w.commits()), (vec![false, false], 2), "{:?}", w.results());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_owner_saves_while_a_check_runs_is_not_checked() {
    let slow = "ping -n 3 127.0.0.1";
    let commit = || exec("git add -A && git commit -m x");
    let w = World::new(&format!("## Git\nTrước khi commit: `{slow}`"), vec![exec(slow), commit(), exec(slow), commit()]).await;
    let chat = w.chat().await;
    let mut bus = w.state.subscribe();
    let saves = async {
        // As soon as the first step runs.
        while !bus.recv().await.unwrap().payload["tool_events"].as_array().is_some_and(|l| l.iter().any(|t| t["status"] == "running")) {}
        w.put("a.txt", "two\n");
    };
    tokio::join!(w.say(&chat, "kiểm tra rồi commit"), saves);
    assert_eq!((w.refused(), w.commits()), (vec![false, true, false, false], 2), "{:?}", w.results());
    assert!(w.results()[1].contains("`a.txt` changed while it ran"), "{}", w.results()[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_without_tests_leaves_it_to_the_owner() {
    // npm's placeholder is no test.
    let package = r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#;
    for (answer, commits, asked) in [(approval::Answer::Once, 3, 2), (approval::Answer::Session, 3, 1), (approval::Answer::Deny, 1, 1)] {
        let w = World::new("## Git\nChạy test trước khi commit.", vec![exec("git commit --allow-empty -m x"), exec("git commit --allow-empty -m y")]).await;
        w.put("package.json", package);
        let chat = w.chat().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (whys, id) = (seen.clone(), chat.clone());
        let owner = tokio::spawn(async move {
            loop {
                for a in approval::pending(&id) {
                    whys.lock().unwrap().push(a.why.clone());
                    approval::answer(&a.id, answer);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        w.say(&chat, "commit đi").await;
        owner.abort();
        let whys = seen.lock().unwrap().clone();
        assert!(whys.iter().all(|y| y.contains("“Chạy test trước khi commit.” This project has no tests to run before the commit")), "{whys:?}");
        if answer != approval::Answer::Deny {
            assert_eq!((w.commits(), whys.len()), (commits, asked), "{:?}", w.results());
        } else {
            assert_eq!(w.commits(), commits, "{:?}", w.results());
        }
    }
    // Where nobody can be asked there is nothing to wait for: it is said.
    let w = World::new("## Git\nChạy test trước khi commit.", vec![exec("git commit --allow-empty -m x")]).await;
    let chat = w.chat().await;
    let mut bus = w.state.subscribe();
    deliver_background(&w.state, &local_session_key(&chat), TurnInput::background(InputOrigin::Cron, "tối".into(), "Commit the day's work.".into())).await;
    let turn = Turn(until_turn_end(&mut bus, &chat).await);
    assert_eq!(w.commits(), 2, "{:?}", w.results());
    assert!(turn.notices().iter().any(|n| n.starts_with("The commit goes ahead unchecked.") && n.contains("no tests to run")), "{:?}", turn.notices());
}

/// "Trước khi push: …" and "Không push khi … chưa pass": the commit goes
/// through, the push waits for the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_waits_for_its_check_and_a_commit_does_not() {
    for rule in ["## Git\nTrước khi push: `git grep one`", "## Git\nKhông push khi `git grep one` chưa pass."] {
        let w = World::new(
            rule,
            vec![
                exec("git commit --allow-empty -m a"),
                exec("git push origin HEAD:work"),
                exec("git grep one && git push origin HEAD:work"),
                Step::Says("Đã đẩy."),
                exec("echo two > b.txt && git add -A && git commit -m b"),
                exec("git push origin HEAD:work"),
                exec("git grep one"),
                exec("git push origin HEAD:work"),
            ],
        )
        .await;
        let there = w.root.join("remote.git");
        std::fs::create_dir_all(&there).unwrap();
        git_in(&there, &["init", "-q", "--bare", "-b", "main"]);
        w.git(&["remote", "add", "origin", &there.to_string_lossy()]);
        let chat = w.chat().await;
        w.say(&chat, "đẩy lên").await;
        assert_eq!(w.refused(), [false, true, false], "{rule}: {:?}", w.results());
        assert!(w.results()[1].contains("run `git grep one` first"), "{}", w.results()[1]);
        assert_eq!(git_in(&there, &["rev-list", "--count", "work"]).trim(), "2", "{rule}");
        w.say(&chat, "làm tiếp").await;
        assert_eq!(w.refused()[3..], [false, true, false, false], "{rule}: a new commit wants the check again: {:?}", w.results());
        assert_eq!(git_in(&there, &["rev-list", "--count", "work"]).trim(), "3", "{rule}");
    }
}

// --------------------------------------------------- judged when a call runs

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_is_judged_by_what_stands_there_when_it_runs() {
    // The second call means something only after the first.
    let w = World::new(
        "## Git\nCấm lệnh: git push\nKhông commit vào main.",
        vec![
            Step::Calls(vec![write("push.sh", "git push origin main\n"), ("exec", json!({ "command": "bash push.sh" }))]),
            Step::Calls(vec![write("package.json", r#"{"scripts":{"ship":"git push origin main"}}"#), ("exec", json!({ "command": "npm run ship" }))]),
            Step::Says("Thôi."),
            Step::Calls(vec![("exec", json!({ "command": "git switch main" })), ("exec", json!({ "command": "git commit --allow-empty -m x" }))]),
        ],
    )
    .await;
    let there = w.root.join("remote.git");
    std::fs::create_dir_all(&there).unwrap();
    git_in(&there, &["init", "-q", "--bare", "-b", "main"]);
    w.git(&["remote", "add", "origin", &there.to_string_lossy()]);
    w.git(&["switch", "-q", "-c", "work"]);
    let chat = w.chat().await;
    let turn = w.say(&chat, "đẩy lên").await;
    assert_eq!(w.refused(), [false, true, false, true], "{:?}", w.results());
    assert_eq!(turn.notices().len(), 2, "{:?}", turn.notices());
    assert!(git_in(&there, &["for-each-ref"]).is_empty(), "nothing was pushed");
    w.say(&chat, "commit").await;
    assert_eq!(w.refused()[4..], [false, true], "{:?}", w.results());
    assert_eq!(w.commits(), 1);
}

// -------------------------------------------------------- before work is done

const END: &str = "## Kiểm tra\nTrước khi xong: `echo da-kiem`";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_before_the_end_runs_for_every_kind_of_change() {
    // Made by a command nobody took note of.
    let w = World::new(END, vec![exec("echo hai > b.txt"), Step::Says("Xong."), exec("git status --short"), Step::Says("Có b.txt."), Step::Says("Chào bạn!"), exec("git add -A && git commit -qm x"), Step::Says("Đã commit.")]).await;
    let chat = w.chat().await;
    assert_eq!(w.say(&chat, "tạo tệp").await.checks(), ["echo da-kiem"]);
    assert_eq!(w.requests(), 2, "without a request more");
    // Looking, talking and committing what was checked are no new work.
    for words in ["xem lại", "chào", "commit đi"] {
        assert_eq!(w.say(&chat, words).await.checks(), Vec::<String>::new(), "{words}");
    }

    // By a helper with a shell command: once, and not inside the helper.
    let w = World::new(END, vec![call("spawn", json!({ "task": HELP, "agent": "general" })), exec("echo ba > c.txt"), Step::Says("Written.")]).await;
    let chat = w.chat().await;
    assert_eq!(w.say(&chat, "nhờ trợ lý").await.checks(), ["echo da-kiem"]);
    assert_eq!(w.requests(), 4);

    // Not twice when the agent has just run it itself.
    let w = World::new(END, vec![call("write_file", write("b.txt", "x").1), exec("echo da-kiem"), Step::Says("Xong.")]).await;
    let chat = w.chat().await;
    assert_eq!(w.say(&chat, "làm đi").await.checks(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_command_writes_after_the_turn_is_checked_when_it_ends() {
    let slow = "ping -n 3 127.0.0.1 > /dev/null; echo hai > b.txt";
    let w = World::new(END, vec![call("exec", json!({ "command": slow, "yield_time_ms": 250 })), Step::Says("Đang tạo."), Step::Says("Đã tạo.")]).await;
    let chat = w.chat().await;
    assert_eq!(w.say(&chat, "tạo tệp").await.checks(), Vec::<String>::new(), "nothing has been changed yet");
    let mut bus = w.state.subscribe();
    assert_eq!(Turn(until_turn_end(&mut bus, &chat).await).checks(), ["echo da-kiem"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_for_some_files_looks_at_what_a_command_changed() {
    let rule = "## Tài liệu\nĐường dẫn: *.md\nTrước khi xong: `echo da-kiem`";
    for (file, checks) in [("b.md", 1), ("b.txt", 0)] {
        let w = World::new(rule, vec![exec(&format!("echo hai > {file}")), Step::Says("Xong.")]).await;
        let chat = w.chat().await;
        assert_eq!(w.say(&chat, "tạo tệp").await.checks().len(), checks, "{file}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_is_made_to_end_checks_once_and_says_so() {
    // Three refused steps, then an answer.
    let push = || exec("git push");
    let steps = || vec![call("write_file", write("b.txt", "x").1), push(), push(), push(), Step::Says("Mình không đẩy được.")];
    let w = World::new(&format!("{END}\n\n## Git\nCấm lệnh: git push"), steps()).await;
    let chat = w.chat().await;
    let turn = w.say(&chat, "làm rồi đẩy").await;
    assert_eq!(turn.checks(), ["echo da-kiem"]);
    assert!(turn.notices().iter().any(|n| n.contains("Checked before the end, as a rule wants: `echo da-kiem` passed")), "{:?}", turn.notices());

    // It fails: no further round, the user hears it, and so does the next turn.
    let w = World::new("## Kiểm tra\nTrước khi xong: `git grep khong-co-dau`\n\n## Git\nCấm lệnh: git push", steps()).await;
    let chat = w.chat().await;
    let turn = w.say(&chat, "làm rồi đẩy").await;
    assert_eq!((turn.checks().len(), w.requests()), (1, 5));
    assert!(turn.notices().iter().any(|n| n.contains("`git grep khong-co-dau`, which a rule wants before work is done, fails; the work is not finished")), "{:?}", turn.notices());
    w.say(&chat, "làm tiếp đi").await;
    let seen = w.log.lock().unwrap()[5]["messages"].to_string();
    assert!(seen.contains("The last turn ended with `git grep khong-co-dau` failing"), "{seen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turn_leaves_its_work_to_the_next_one() {
    let w = World::new(END, vec![call("write_file", write("b.txt", "x").1), Step::Fails, Step::Says("Đã xong rồi.")]).await;
    let chat = w.chat().await;
    assert_eq!(w.say(&chat, "làm đi").await.checks(), Vec::<String>::new(), "it broke off");
    assert_eq!(w.say(&chat, "làm tiếp đi").await.checks(), ["echo da-kiem"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rules_command_does_not_replace_the_apps_own_check() {
    // Both run; what fails comes back in one message.
    let w = World::with(END, vec![call("write_file", write("b.txt", "x").1), Step::Says("Xong."), Step::Says("Đã sửa.")], |cfg| cfg.tools.coding.verify_command = "git grep tu-kiem".into()).await;
    let chat = w.chat().await;
    let turn = w.say(&chat, "làm đi").await;
    assert_eq!(turn.checks()[..2], ["echo da-kiem", "git grep tu-kiem"], "{:?}", turn.checks());
    assert!(w.log.lock().unwrap()[2]["messages"].to_string().contains("git grep tu-kiem"), "the model hears what failed");
}

/// The user writes while the second check runs. What the first one has found
/// stands in front of his message: the next look would take the same errors for
/// ones that were left although the model had been asked about them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_failed_is_told_although_a_message_puts_the_rest_off() {
    let steps = vec![call("write_file", write("b.txt", "x").1), Step::Says("Xong."), Step::Says("9 giờ.")];
    let w = World::with("## Kiểm tra\nTrước khi xong: `git grep khong-co-dau`", steps, |cfg| cfg.tools.coding.verify_command = "Start-Sleep -Seconds 120".into()).await;
    let chat = w.chat().await;
    let mut bus = w.state.subscribe();
    let send = async |words: &str| {
        commands::submit(&w.state, UserInput { chat_id: chat.clone(), text: words.into(), attachments: vec![], model_preset: None, voice: false }).await;
    };
    send("làm đi").await;
    let mut second_runs = false;
    for _ in 0..3_000 {
        second_runs = w.state.exec_sessions.list(None).await.to_string().contains("Start-Sleep");
        if second_runs {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(second_runs && w.requests() == 2);
    send("mấy giờ rồi?").await;
    for _ in 0..3_000 {
        if w.requests() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen = w.log.lock().unwrap()[2]["messages"].to_string();
    let (failed, asked) = (seen.find("Fix round 1 of 2"), seen.find("mấy giờ rồi?"));
    assert!(seen.contains("`git grep khong-co-dau`") && failed.is_some() && failed < asked, "{seen}");
    commands::stop_turn(&w.state, &chat).await;
    until_turn_end(&mut bus, &chat).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_the_project_does_not_have_is_said_once() {
    // A price list in a folder without package.json.
    let w = World::new("## Mã nguồn\nLuôn chạy `npm run lint` trước khi báo xong.", vec![call("write_file", write("bao-gia.md", "Áo: 125.000").1), Step::Says("Đã viết."), call("write_file", write("bao-gia-2.md", "Quần: 210.000").1), Step::Says("Đã viết.")]).await;
    let chat = w.chat().await;
    let turn = w.say(&chat, "viết báo giá").await;
    assert_eq!((turn.checks().len(), w.requests()), (0, 2), "{:?}", turn.checks());
    assert_eq!(turn.notices().iter().filter(|n| n.contains("`npm run lint` was not run: this project has no such command")).count(), 1, "{:?}", turn.notices());
    let turn = w.say(&chat, "viết thêm").await;
    assert_eq!((turn.checks().len(), turn.notices().len(), w.requests()), (0, 0, 4), "once in a chat is enough: {:?}", turn.notices());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tests_beside_a_file_run_without_a_manifest() {
    // calc.py and test_calc.py, and nothing else.
    if punibot_core::coding::cli_agents::which("python").is_none() {
        return;
    }
    let steps = || vec![exec("echo 'def add(a, b): return a - b' > calc.py"), Step::Says("Xong."), exec("echo 'def add(a, b): return a + b' > calc.py"), Step::Says("Đã sửa.")];
    let w = World::new("## Test\nChạy test trước khi xong.", steps()).await;
    w.put("calc.py", "def add(a, b): return a + b\n");
    w.put("test_calc.py", "import unittest\nfrom calc import add\n\nclass T(unittest.TestCase):\n    def test_add(self):\n        self.assertEqual(add(1, 2), 3)\n");
    w.git(&["add", "-A"]);
    w.git(&["commit", "-qm", "calc"]);
    let chat = w.chat().await;
    let turn = w.say(&chat, "sửa calc").await;
    assert_eq!(turn.checks(), ["python -m unittest -q 'test_calc.py'"; 2], "it fails, is put right and passes");
    assert!(w.log.lock().unwrap()[2]["messages"].to_string().contains("AssertionError"), "the model sees why");
    assert_eq!(w.requests(), 4);

    // No test anywhere: said, and no round lost.
    let w = World::new("## Test\nChạy test trước khi xong.", vec![call("write_file", write("tool.py", "print(1)\n").1), Step::Says("Xong.")]).await;
    let chat = w.chat().await;
    let turn = w.say(&chat, "viết công cụ").await;
    assert!(turn.notices().iter().any(|n| n.starts_with("No tests were run: none were found")), "{:?}", turn.notices());
    assert_eq!(w.requests(), 2);
}
