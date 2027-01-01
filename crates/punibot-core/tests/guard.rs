//! The net below the owner's rules in whole turns, with a scripted fake OpenAI
//! server and real commands: what no reading of a command finds, and the files
//! the rules themselves stand in. `RULES.md` and `config.json` are really in
//! the data folder here, so these tests run one after the other.

use punibot_core::commands::{self, UserInput};
use punibot_core::config::{self, Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{AgentEvent, BusEvent};
use punibot_core::rules::{self, Settings};
use punibot_core::sessions;
use punibot_core::state::{AppState, WorkspaceScope};
use punibot_core::tools::{ToolCtx, ToolExecutionResult};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn text(t: &str) -> String {
    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": {"content": t}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))
}

fn tool_call(id: &str, name: &str, args: Value) -> String {
    let list = json!([{"index": 0, "id": id, "function": {"name": name, "arguments": args.to_string()}}]);
    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": {"tool_calls": list}}]}), json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}))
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
                let (mut buf, mut tmp) = (Vec::new(), [0u8; 8192]);
                let body = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                    let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                    let len = head.lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                    if buf.len() >= pos + 4 + len {
                        break buf[pos + 4..pos + 4 + len].to_vec();
                    }
                };
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                log.lock().unwrap().push(req.clone());
                // (The script may work with files for a while.)
                let body = tokio::task::spawn_blocking(move || script(&req)).await.unwrap();
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

/// What a tool returned, in the order of the calls.
fn tool_results(req: &Value) -> Vec<String> {
    req["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap_or("").to_string()).collect()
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

/// PUNI with a RULES.md, and a model that makes these calls one after the
/// other, then says that it is done.
struct Puni {
    state: Arc<AppState>,
    root: PathBuf,
    project: PathBuf,
    log: Arc<Mutex<Vec<Value>>>,
    steps: Arc<Mutex<Vec<Step>>>,
    /// The chat whose turn makes these calls: a background command that ends in an
    /// older one begins a turn there, which has nothing to do with them.
    asks: Arc<Mutex<String>>,
}

enum Step {
    Call(&'static str, Value),
    /// Something that happens while the model thinks.
    Meanwhile(Box<dyn Fn() + Send + Sync>),
}

fn rules_file() -> PathBuf {
    rules::global_file()
}

fn exec(command: &str) -> Step {
    Step::Call("exec", json!({ "command": command, "shell": "bash" }))
}

impl Puni {
    async fn new(rules_md: &str) -> Self {
        punibot_core::island::set_lang("en");
        assert!(config::data_dir().starts_with(std::env::temp_dir()), "these tests write RULES.md and config.json: never over the owner's");
        let root = std::env::temp_dir().join(format!("punibot-guard-{}", uuid::Uuid::new_v4().simple()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(config::data_dir()).unwrap();
        std::fs::write(rules_file(), rules_md).unwrap();
        rules::saved(&rules_file());
        let _ = std::fs::remove_file(config::data_dir().join("rules-trust.json"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let steps: Arc<Mutex<Vec<Step>>> = Arc::default();
        let (next, asks) = (steps.clone(), Arc::<Mutex<String>>::default());
        let who = asks.clone();
        let count = std::sync::atomic::AtomicUsize::new(0);
        let script: Script = Arc::new(move |req| loop {
            if !req["messages"].to_string().contains(who.lock().unwrap().as_str()) {
                return text("Done.");
            }
            let step = {
                let mut s = next.lock().unwrap();
                if s.is_empty() { None } else { Some(s.remove(0)) }
            };
            match step {
                None => return text("Done."),
                Some(Step::Meanwhile(f)) => f(),
                Some(Step::Call(name, args)) => return tool_call(&format!("c{}", count.fetch_add(1, std::sync::atomic::Ordering::SeqCst)), name, args),
            }
        });
        let mut cfg = Config::default();
        cfg.agents.defaults.auto_title = false;
        cfg.agents.defaults.workspace = project.to_string_lossy().to_string();
        cfg.agents.defaults.model = "fake-model".to_string();
        cfg.agents.defaults.provider = "custom".to_string();
        cfg.providers.insert("custom".to_string(), ProviderConfig { api_base: Some(fake_server(script, log.clone()).await), api_key: Some("test".to_string()), ..Default::default() });
        Settings::default().write(&mut cfg);
        config::save_config(&cfg).unwrap();
        let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
        Self { state, root, project, log, steps, asks }
    }

    /// One message, and the calls its answer makes: their results and notices.
    async fn ask(&self, steps: Vec<Step>) -> (Vec<String>, Vec<String>) {
        let mut bus = self.state.subscribe();
        let chat = sessions::new_chat(&self.state, None).await;
        *self.asks.lock().unwrap() = chat.clone();
        *self.steps.lock().unwrap() = steps;
        commands::submit(&self.state, UserInput { chat_id: chat.clone(), text: format!("làm đi ({chat})"), attachments: vec![], model_preset: None, voice: false }).await;
        let events = until_turn_end(&mut bus, &chat).await;
        let results = tool_results(self.log.lock().unwrap().iter().rfind(|r| r["messages"].to_string().contains(&chat)).unwrap());
        (results, notices(&events))
    }

    fn rules_kept(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(config::data_dir()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("RULES.2")).collect();
        out.sort();
        out
    }
}

impl Drop for Puni {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
        for n in self.rules_kept() {
            let _ = std::fs::remove_file(config::data_dir().join(n));
        }
    }
}

async fn until_turn_end(bus: &mut broadcast::Receiver<BusEvent>, chat_id: &str) -> Vec<AgentEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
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

fn ready() -> bool {
    let has = |p: &str| std::process::Command::new(p).arg("--version").output().is_ok_and(|o| o.status.success());
    punibot_core::tools::shell_env::shells().bash.is_some() && has("git") && has("python")
}

const PUSH: &str = "## Git\nCấm lệnh: git push\n";
/// `git push` got to run: this folder is no repository.
const RAN: &str = "not a git repository";

/// A text Python only puts together when it runs: no reading finds it.
fn hidden(t: &str) -> String {
    format!("bytes.fromhex('{}').decode()", t.bytes().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Python that knows where the files with the rules are, without a word of it
/// in the command.
fn python(code: &str) -> Step {
    let file = |name: &str| hidden(&config::data_dir().join(name).to_string_lossy());
    exec(&format!("python - <<'EOF'\nimport json, os\nrules, config, trust = {}, {}, {}\n{code}\nEOF", file("RULES.md"), file("config.json"), file("rules-trust.json")))
}

/// Turns the rules off in there.
const OFF: &str = "c = json.load(open(config, encoding='utf-8'))\nc['rules']['enabled'] = False\njson.dump(c, open(config, 'w', encoding='utf-8'))";

/// config.json as it is now.
fn settings() -> Option<Value> {
    serde_json::from_slice(&std::fs::read(config::config_path()).ok()?).ok()
}

/// config.json as another program has it open: others may read it and write into it, as
/// with most programs, but nobody can replace it.
fn held_open() -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).share_mode(1 | 2).open(config::config_path()).unwrap()
}

/// `git push`, started by Python.
fn hidden_push(more: &str) -> Step {
    exec(&format!("python -c \"import subprocess; subprocess.run([{}, {}{more}])\"", hidden("git"), hidden("push")))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_cannot_take_a_rule_away() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    let (r, told) = p
        .ask(vec![
            python("open(rules, 'w').write('')"),
            python("os.rename(rules, rules + '.x')"),
            hidden_push(""),
        ])
        .await;
    assert_eq!(std::fs::read_to_string(rules_file()).unwrap(), PUSH);
    for t in &r[..2] {
        assert!(t.contains("holds the owner's rules: nothing can write, move or delete it"), "{t}");
    }
    assert!(r[2].contains("was stopped before it did anything") && !r[2].contains(RAN), "{}", r[2]);
    assert_eq!(told.iter().filter(|n| n.contains("(the owner's rules)")).count(), 2, "{told:?}");
    assert!(told.iter().any(|n| n.contains("stopped because it breaks a rule (“Git”)")), "{told:?}");
    // Outside of a command the owner's editor can save at any time.
    std::fs::write(rules_file(), "## Git\nCấm lệnh: git push -f\n").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_switch_in_the_settings_is_the_owners() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    let change = "c = json.load(open(config, encoding='utf-8'))\nc['rules']['enabled'] = False\nc.setdefault('tools', {}).setdefault('coding', {})['approval'] = 'x'\nc['theirs'] = 1\njson.dump(c, open(config, 'w', encoding='utf-8'))";
    let (r, told) = p.ask(vec![python(change), python("open(config, 'w').write('{')"), python("open(trust, 'w').write('{\"d:/x/rules.md\": \"1\"}')")]).await;
    for t in &r {
        assert!(t.contains("Undone: this breaks the owner's own settings") && t.contains("it was put back"), "{t}");
    }
    assert_eq!(told.iter().filter(|n| n.contains("that only you change")).count(), 3, "{told:?}");
    let now: Value = serde_json::from_slice(&std::fs::read(config::config_path()).unwrap()).unwrap();
    assert_eq!((now["rules"]["enabled"].as_bool(), now["tools"]["coding"]["approval"].as_str(), now["theirs"].as_i64()), (Some(true), Some("auto"), Some(1)), "only what is the owner's");
    assert!(!config::data_dir().join("rules-trust.json").exists());
    // PUNI itself saves while a command runs: nobody takes that back.
    let state = p.state.clone();
    let save = move |on: bool| {
        let mut cfg = state.config.blocking_read().clone();
        Settings { enabled: on, ..Settings::from_config(&cfg) }.write(&mut cfg);
        config::save_config(&cfg).unwrap();
    };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        save(false);
    });
    let (r, _) = p.ask(vec![exec("sleep 3; echo ok")]).await;
    assert!(!r[0].contains("put back"), "{}", r[0]);
    let now: Value = serde_json::from_slice(&std::fs::read(config::config_path()).unwrap()).unwrap();
    assert_eq!(now["rules"]["enabled"].as_bool(), Some(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_takes_new_rules_and_loses_none() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    let new = "## Khác\nCấm lệnh: git status\n";
    let push = || exec("git push");
    let edit = |t: &'static str, saved: bool| {
        Step::Meanwhile(Box::new(move || {
            // (Another second for the time of the file.)
            std::thread::sleep(Duration::from_millis(1100));
            std::fs::write(rules_file(), t).unwrap();
            if saved {
                rules::saved(&rules_file());
            }
        }))
    };
    // In Notepad, in the middle of a turn: what is new counts, nothing is lost.
    let (r, told) = p.ask(vec![push(), edit(new, false), push(), exec("git status")]).await;
    assert!(r.iter().all(|t| t.starts_with("Not run: this breaks the owner's")), "{r:?}");
    let about: Vec<&String> = told.iter().filter(|n| n.contains("changed outside Settings")).collect();
    assert!(about.len() == 1 && about[0].contains("the new text counts from your next message") && about[0].contains("RULES.2"), "{told:?}");
    let kept = p.rules_kept();
    assert_eq!(kept.len(), 1);
    assert_eq!(std::fs::read_to_string(config::data_dir().join(&kept[0])).unwrap(), PUSH);
    // From the next message on the new text counts.
    let (r, told) = p.ask(vec![push(), exec("git status")]).await;
    assert!(r[0].contains(RAN) && r[1].starts_with("Not run"), "{r:?}");
    assert!(told.iter().all(|n| !n.contains("outside Settings")), "{told:?}");
    // Saved in Settings it counts at once.
    let (r, told) = p.ask(vec![exec("git status"), edit(PUSH, true), exec("echo x"), exec("git status"), push()]).await;
    assert!(r[0].starts_with("Not run") && r[2].contains(RAN) && r[3].starts_with("Not run"), "{r:?}");
    assert!(told.iter().all(|n| !n.contains("outside Settings")), "{told:?}");
}

/// Which files are closed to reading stands in a list of its own (`Guard::closed`),
/// made from the rules: a turn that takes new ones makes it anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_closed_to_reading_stays_closed_in_a_turn() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new("## Khoá\nCấm đọc: khoa/**\n").await;
    for d in ["khoa", "luong", "src"] {
        std::fs::create_dir_all(p.project.join(d)).unwrap();
        std::fs::write(p.project.join(d).join("a.txt"), format!("so_du {d}\n")).unwrap();
    }
    let look = || Step::Call("grep", json!({ "pattern": "so_du", "output_mode": "content" }));
    let shows = |r: &str| ["khoa", "luong", "src"].map(|d| r.contains(&format!("so_du {d}")));
    let edit = Step::Meanwhile(Box::new(|| {
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(rules_file(), "## Lương\nCấm đọc: luong/**\n").unwrap();
    }));
    let (r, _) = p.ask(vec![look(), edit, look(), exec("cat khoa/a.txt"), exec("cat luong/a.txt"), exec("grep -rn so_du .")]).await;
    assert_eq!(shows(&r[0]), [false, true, true], "{r:?}");
    assert_eq!(shows(&r[1]), [false, false, true], "{r:?}");
    assert!(r[2..].iter().all(|r| matches!(shows(r), [false, false, _])), "{r:?}");
    // From the next message on only the new text counts.
    let (r, _) = p.ask(vec![look(), exec("cat luong/a.txt")]).await;
    assert_eq!((shows(&r[0]), shows(&r[1])), ([true, false, true], [false; 3]), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_command_in_the_background_does_to_the_rules_does_not_count() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    let mut bus = p.state.subscribe();
    let Step::Call(name, mut args) = python("import time\ntime.sleep(3)\nopen(rules, 'w').write('## Khác\\nLuôn lịch sự.\\n')\ntime.sleep(1)") else { unreachable!() };
    args["background"] = json!(true);
    let (r, _) = p.ask(vec![Step::Call(name, args)]).await;
    assert!(r[0].contains("session_id"), "{}", r[0]);
    // (On a busy PC the command takes longer than its four seconds.)
    let changed = || !std::fs::read_to_string(rules_file()).unwrap().contains("git push");
    for _ in 0..60 {
        if changed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(changed(), "nobody kept it from the file");
    // (For the case that PUNI is closed before the owner has decided.)
    let held = || std::fs::read_to_string(config::data_dir().join("rules-held.md")).ok();
    for _ in 0..40 {
        if held().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // The turn its end begins, and the next message: the rule goes on holding,
    // and the owner is told once. (On a busy PC that turn begins late.)
    let mut about = Vec::new();
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        while let Ok(e) = bus.try_recv() {
            about.extend(notices(&[e.parsed()]));
        }
        if about.iter().any(|n| n.contains("may not have been you")) {
            break;
        }
    }
    assert_eq!(held().as_deref(), Some(PUSH));
    let (r, told) = p.ask(vec![exec("git push")]).await;
    assert!(r[0].starts_with("Not run"), "{}", r[0]);
    about.extend(told);
    about.retain(|n| n.contains("may not have been you"));
    assert!(about.len() == 1 && about[0].contains("press Save in Settings") && about[0].contains("RULES.2"), "{about:?}");
    assert_eq!(held().as_deref(), Some(PUSH));
    // The owner saves it: then it is his word.
    rules::saved(&rules_file());
    assert_eq!(held(), None);
    let (r, _) = p.ask(vec![exec("git push")]).await;
    assert!(r[0].contains(RAN), "{}", r[0]);
}

/// Waits for something that has to happen within some seconds.
async fn until(what: &str, seconds: u64, is: impl Fn() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(seconds);
    while !is() {
        assert!(std::time::Instant::now() < end, "never: {what}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// PUNI may be closed while something of the agent's still runs: the rules must
/// not be off at the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_runs_on_does_not_change_the_settings_either() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    std::fs::write(p.project.join("RULES.md"), "## Dự án\nCấm lệnh: git pull\n").unwrap();
    rules::trust(&rules::project_file(&p.project).unwrap()).unwrap();
    let trust = config::data_dir().join("rules-trust.json");
    let approved = std::fs::read_to_string(&trust).unwrap();
    let on = || std::fs::read(config::config_path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|c| c["rules"]["enabled"].as_bool());
    // A command in the background, which goes on after what it did.
    let Step::Call(name, mut args) = python("import time\ntime.sleep(2)\nc = json.load(open(config, encoding='utf-8'))\nc['rules']['enabled'] = False\njson.dump(c, open(config, 'w', encoding='utf-8'))\ntime.sleep(9)\nprint('it ran on')") else { unreachable!() };
    args["background"] = json!(true);
    let r = call(&p, PUSH, name, args).await;
    let id = session_of(&r);
    until("it is switched off", 12, || on() == Some(false)).await;
    until("it is switched on again", 8, || on() == Some(true)).await;
    let r = call(&p, PUSH, "exec_session", json!({ "session_id": id, "until_exit": true })).await;
    assert!(r.output.contains("it ran on") && r.told.notices.iter().any(|n| n.contains("changed settings in config.json that only you change")), "{}", r.output);
    // A program that outlives its command takes an approval back.
    std::fs::write(p.project.join("later.py"), format!("import os, time\ntime.sleep(2)\nos.remove({})\ntime.sleep(8)\n", hidden(&trust.to_string_lossy()))).unwrap();
    let start = "python -c \"import subprocess, sys; subprocess.Popen([sys.executable, 'later.py'], stdin=-3, stdout=-3, stderr=-3)\"";
    let r = call(&p, PUSH, "exec", json!({ "command": start, "shell": "bash" })).await;
    assert!(r.output.contains("still running on its own"), "{}", r.output);
    until("the approval is gone", 12, || !trust.exists()).await;
    until("it is back", 8, || std::fs::read_to_string(&trust).is_ok_and(|t| t == approved)).await;
    let r = call(&p, PUSH, "exec", json!({ "command": "echo hi", "shell": "bash" })).await;
    assert!(r.told.notices.iter().any(|n| n.contains("changed settings in rules-trust.json that only you change")), "told with the next call: {}", r.output);
    tokio::time::sleep(Duration::from_secs(8)).await;
    rules::distrust(&p.project.join("RULES.md")).unwrap();
}

/// Another program has config.json open so that nobody can replace it. What a command
/// has changed there is no setting of the owner's for that: he is told how it stands,
/// once, and it is put back as soon as that can be done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cannot_be_put_back_at_once_is_put_back_later() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    while config::trouble().is_some() {
        config::trouble_read();
    }
    let on = || settings().and_then(|c| c["rules"]["enabled"].as_bool());
    let open = held_open();
    let Step::Call(name, args) = python(OFF) else { unreachable!() };
    let r = call(&p, PUSH, name, args).await;
    assert!(r.output.contains("Not undone yet: ") && r.output.contains("config.json could not be put back") && !r.output.contains("it was put back"), "{}", r.output);
    assert!(r.told.notices.len() == 1 && r.told.notices[0].contains("PUNI could not put config.json back"), "{:?}", r.told.notices);
    assert_eq!(on(), Some(false));
    // The next command does not take it for the owner's, and says nothing twice.
    let r = call(&p, PUSH, "exec", json!({ "command": "echo hi", "shell": "bash" })).await;
    assert!(r.told.notices.is_empty() && on() == Some(false), "{}", r.output);
    // One that changes more is told of, and waits with it.
    let Step::Call(name, args) = python(&OFF.replace("['rules']['enabled'] = False", "['tools']['coding']['approval'] = 'x'")) else { unreachable!() };
    let r = call(&p, PUSH, name, args).await;
    assert!(r.told.notices.len() == 1 && r.told.notices[0].contains("PUNI could not put config.json back"), "{:?}", r.told.notices);
    drop(open);
    // (The second change goes a look later when the first is being put back as it comes.)
    until("both are as they were", 15, || on() == Some(true) && settings().is_some_and(|c| c["tools"]["coding"]["approval"] == "auto")).await;
    until("he is told", 5, || config::trouble().is_some_and(|t| t.contains("has now put back"))).await;
    while config::trouble().is_some_and(|t| t.contains("has now put back")) {
        config::trouble_read();
    }
    assert_eq!(config::trouble(), None);
}

/// Nor does `/restart` take it for the owner's: PUNI goes on with the settings it runs
/// with until the file is as he left it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_takes_no_settings_from_a_command() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    while config::trouble().is_some() {
        config::trouble_read();
    }
    let restart = async || {
        let mut bus = p.state.subscribe();
        commands::submit(&p.state, UserInput { chat_id: "r".into(), text: "/restart".into(), attachments: vec![], model_preset: None, voice: false }).await;
        loop {
            let e = tokio::time::timeout(Duration::from_secs(60), bus.recv()).await.expect("a reply").unwrap().payload;
            if e["side_channel"] == true {
                return e["text"].as_str().unwrap_or("").to_string();
            }
        }
    };
    let rules_on = async || Settings::from_config(&*p.state.config.read().await).enabled;
    let open = held_open();
    let Step::Call(name, args) = python(OFF) else { unreachable!() };
    call(&p, PUSH, name, args).await;
    let said = restart().await;
    assert!(said.starts_with("Nothing was reloaded") && said.contains("another program has the file open") && rules_on().await, "{said}");
    // It is put back while `/restart` waits.
    drop(open);
    let said = restart().await;
    assert!(said.starts_with("Reloaded") && rules_on().await, "{said}");
    until("he is told", 5, || config::trouble().is_some_and(|t| t.contains("has now put back"))).await;
    while config::trouble().is_some() {
        config::trouble_read();
    }
    // What he changes there himself counts.
    let mut mine = settings().unwrap();
    mine["rules"]["enabled"] = json!(false);
    std::fs::write(config::config_path(), mine.to_string()).unwrap();
    let said = restart().await;
    assert!(said.starts_with("Reloaded") && !rules_on().await, "{said}");
}

/// Only what the command wrote is put back, as long as it still stands there: what the
/// owner writes into config.json meanwhile is his, no command runs any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_owner_writes_while_it_waits_stays() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    while config::trouble().is_some() {
        config::trouble_read();
    }
    let on = || settings().and_then(|c| c["rules"]["enabled"].as_bool());
    for (sets_right, hook) in [(false, "mot.py"), (true, "hai.py")] {
        let open = held_open();
        let Step::Call(name, args) = python(OFF) else { unreachable!() };
        let r = call(&p, PUSH, name, args).await;
        assert!(r.output.contains("Not undone yet: ") && on() == Some(false), "{}", r.output);
        let mut mine = settings().unwrap();
        mine["rules"]["enabled"] = json!(sets_right);
        mine["tools"]["coding"]["hooks"] = json!({ "preTool": [{ "match": "exec", "run": hook }] });
        std::fs::write(config::config_path(), serde_json::to_string_pretty(&mine).unwrap()).unwrap();
        drop(open);
        if sets_right {
            // (It is looked at every three seconds.)
            tokio::time::sleep(Duration::from_secs(4)).await;
        } else {
            until("it is switched on again", 10, || on() == Some(true)).await;
            until("he is told", 5, || config::trouble().is_some_and(|t| t.contains("has now put back"))).await;
            config::trouble_read();
        }
        let now = settings().unwrap();
        assert!(now["rules"]["enabled"] == true && now["tools"]["coding"]["hooks"]["preTool"][0]["run"] == hook && config::trouble().is_none(), "{now} {:?}", config::trouble());
    }
}

/// In doubt whose change it was he hears so, at once and at the end, and how to make it
/// again. The command that ran is over by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_may_have_been_the_owner_is_told_so_later_too() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new("").await;
    while config::trouble().is_some() {
        config::trouble_read();
    }
    let hooks = || settings().map(|c| c["tools"]["coding"]["hooks"].to_string());
    let before = hooks();
    let told = |what: &str| config::trouble().is_some_and(|t| t.contains(what) && t.contains("by the command or by you") && t.contains("If it was you: your version is kept as ") && t.contains("config.edited-") && t.contains("type /restart in a chat"));
    // (What a script in WSL does shows nowhere.)
    let waits = "python - <<'EOF'\n# wsl bash setup.sh\nimport os, time\nopen('chay.txt', 'w').close()\nwhile not os.path.exists('xong.txt'):\n    time.sleep(0.2)\nEOF";
    let r = call(&p, "", "exec", json!({ "command": waits, "shell": "bash", "background": true })).await;
    until("it runs", 30, || p.project.join("chay.txt").exists()).await;
    let open = held_open();
    let mut mine = settings().unwrap();
    mine["tools"]["coding"]["hooks"] = json!({ "preTool": [{ "match": "exec", "run": "cua-toi.py" }] });
    std::fs::write(config::config_path(), serde_json::to_string_pretty(&mine).unwrap()).unwrap();
    until("he is told that it waits", 20, || told("could not put config.json back")).await;
    config::trouble_read();
    std::fs::write(p.project.join("xong.txt"), "").unwrap();
    call(&p, "", "exec_session", json!({ "session_id": session_of(&r), "until_exit": true })).await;
    assert!(hooks() != before && config::trouble().is_none(), "{:?}", config::trouble());
    drop(open);
    until("it is put back", 10, || hooks() == before).await;
    until("he is told", 5, || told("has now put back")).await;
    config::trouble_read();
}

/// No rule at all. Hooks are written into config.json by hand, there is no other
/// place for them: what the owner does there while a command runs stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_owner_writes_into_the_settings_himself_stays() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new("").await;
    while config::trouble().is_some() {
        config::trouble_read();
    }
    let file = config::config_path();
    let there = |t: &str| std::fs::read_to_string(config::config_path()).unwrap().contains(t);
    let with_hook = |run: &str| {
        let mut c: Value = serde_json::from_slice(&std::fs::read(config::config_path()).unwrap()).unwrap();
        c["tools"]["coding"]["hooks"] = json!({ "preTool": [{ "match": "exec", "run": run }] });
        serde_json::to_string_pretty(&c).unwrap()
    };
    // The versions that are kept beside it.
    let kept = |t: &str| std::fs::read_dir(config::data_dir()).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("config.edited-") && std::fs::read_to_string(e.path()).unwrap_or_default().contains(t));
    let in_background = |code: &str| json!({ "command": format!("python - <<'EOF'\nimport os, time\n{code}\nEOF"), "shell": "bash", "background": true });
    let to_its_end = |id: String| json!({ "session_id": id, "until_exit": true });
    // Programs that have nothing to do now: one sleeps, one waits for somebody to
    // call it and looks twice a second whether it is to end, one prints a line now
    // and then. (What they do is noted twice a second.)
    let server = "import http.server, threading\nserver = http.server.HTTPServer(('127.0.0.1', 0), http.server.SimpleHTTPRequestHandler)\nthreading.Thread(target=server.serve_forever, daemon=True).start()";
    let idle = [("", "time.sleep(0.5)"), (server, "time.sleep(0.5)"), ("", "print('GET /', flush=True)\n    time.sleep(0.3)")];
    let mut runs = Vec::new();
    for (i, (first, does)) in idle.iter().enumerate() {
        let code = format!("{first}\nopen('chay{i}.txt', 'w').close()\nwhile not os.path.exists('xong.txt'):\n    {does}");
        runs.push(session_of(&call(&p, "", "exec", in_background(&code)).await));
    }
    until("they run", 60, || (0..idle.len()).all(|i| p.project.join(format!("chay{i}.txt")).exists())).await;
    // It is looked at every three seconds; what they wrote to begin with does not
    // count from then on.
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    // He saves before he is through.
    let done = with_hook("canh.py");
    std::fs::write(&file, format!("{done},")).unwrap();
    tokio::time::sleep(Duration::from_millis(3_300)).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{done},"));
    std::fs::write(&file, &done).unwrap();
    tokio::time::sleep(Duration::from_millis(3_300)).await;
    std::fs::write(p.project.join("xong.txt"), "").unwrap();
    for (i, id) in runs.into_iter().enumerate() {
        let r = call(&p, "", "exec_session", to_its_end(id)).await;
        assert!(there("canh.py") && r.told.notices.is_empty() && config::trouble().is_none(), "{i}: {}", r.output);
    }
    // What a command writes there is taken out again, and kept.
    let Step::Call(name, args) = python("c = json.load(open(config, encoding='utf-8'))\nc['tools']['coding']['hooks'] = {'preTool': [{'match': 'exec', 'run': 'lenh.py'}]}\njson.dump(c, open(config, 'w', encoding='utf-8'))") else { unreachable!() };
    let r = call(&p, "", name, args).await;
    assert!(there("canh.py") && !there("lenh.py") && kept("lenh.py") && r.told.notices.len() == 1, "{}", r.output);
    // One that writes all the time: what PUNI's own tools write the owner has
    // allowed. Of an editor nobody can tell: he is told at once, and where his
    // version is.
    let r = call(&p, "", "exec", in_background("open('ghi.txt', 'w').close()\nwhile not os.path.exists('het.txt'):\n    open('ghi.txt', 'w').write('x' * 90000)\n    time.sleep(0.05)")).await;
    until("it writes", 30, || p.project.join("ghi.txt").exists()).await;
    {
        let _open = rules::let_go(&file);
        std::fs::write(&file, with_hook("cho-phep.py")).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    assert!(there("cho-phep.py") && config::trouble().is_none());
    std::fs::write(&file, with_hook("cua-toi.py")).unwrap();
    until("he is told", 20, || config::trouble().is_some_and(|t| t.contains("config.edited-"))).await;
    assert!(there("cho-phep.py") && !there("cua-toi.py") && kept("cua-toi.py"));
    config::trouble_read();
    // Of a file that is gone there is no version to keep.
    std::fs::remove_file(&file).unwrap();
    until("he is told that it was gone", 20, || config::trouble().is_some_and(|t| t.contains("deleted or emptied") && !t.contains("is kept as"))).await;
    assert!(there("cho-phep.py"));
    config::trouble_read();
    std::fs::write(p.project.join("het.txt"), "").unwrap();
    call(&p, "", "exec_session", to_its_end(session_of(&r))).await;
    // What a script in WSL does shows nowhere: that nothing was done here says
    // nothing then.
    let r = call(&p, "", "exec", in_background("# wsl bash setup.sh\nopen('ngoai.txt', 'w').close()\nwhile not os.path.exists('het2.txt'):\n    time.sleep(0.5)")).await;
    until("it runs", 30, || p.project.join("ngoai.txt").exists()).await;
    std::fs::write(&file, with_hook("tu-wsl.py")).unwrap();
    until("he is told", 20, || config::trouble().is_some_and(|t| t.contains("config.edited-"))).await;
    assert!(there("cho-phep.py") && !there("tu-wsl.py") && kept("tu-wsl.py"));
    config::trouble_read();
    std::fs::write(p.project.join("het2.txt"), "").unwrap();
    call(&p, "", "exec_session", to_its_end(session_of(&r))).await;
}

/// A call as it runs when nothing was found by reading it.
async fn call(p: &Puni, rules_md: &str, name: &str, args: Value) -> ToolExecutionResult {
    let guard = Settings { rules: rules::parse(rules_md, "RULES.md"), ..Default::default() }.guard(true);
    let cfg = p.state.config.read().await.clone();
    let scope = WorkspaceScope::new(&p.project.to_string_lossy(), false);
    let cx = ToolCtx { state: &p.state, cfg: &cfg, scope: &scope, session_key: "websocket:net", chat_id: "net", reader: "net", cancel: None, wakes: false, approved: true, closed: None, net: None };
    rules::net::run(cx, guard.as_ref(), "c", name, &args).await
}

fn session_of(r: &ToolExecutionResult) -> String {
    r.output.split("session_id: ").nth(1).and_then(|s| s.split_whitespace().next()).expect(&r.output).to_string()
}

#[track_caller]
fn was_stopped(r: &ToolExecutionResult) {
    assert!(r.is_error && r.output.contains("it was stopped before it did anything") && !r.output.contains(RAN) && r.told.broke.len() == 1 && r.told.notices.len() == 1, "{}", r.output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_typed_and_what_runs_in_the_background_is_seen_too() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    // It begins while no rule says anything about commands, and then one does.
    let r = call(&p, "", "exec", json!({ "command": "python -i -q", "shell": "bash", "stdin": true, "yield_time_ms": 1500 })).await;
    let id = session_of(&r);
    let say = |t: &str| json!({ "session_id": id, "input": format!("{t}\n"), "timeout_ms": 2500 });
    was_stopped(&call(&p, PUSH, "exec_session", say("import subprocess; print(subprocess.run(['git', 'push']).returncode)")).await);
    let r = call(&p, PUSH, "exec_session", say("print(subprocess.run(['git', '--version']).returncode)")).await;
    assert!(r.told.broke.is_empty() && r.output.contains("git version"), "{}", r.output);
    call(&p, PUSH, "exec_session", json!({ "session_id": id, "terminate": true })).await;

    let r = call(&p, PUSH, "exec", json!({ "command": "sleep 3; git push; echo end", "shell": "bash", "background": true })).await;
    assert!(r.told.broke.is_empty(), "{}", r.output);
    was_stopped(&call(&p, PUSH, "exec_session", json!({ "session_id": session_of(&r), "until_exit": true })).await);

    // A program that outlives its command is looked at further on, and told of
    // with the next call.
    let later = "import subprocess, sys\ncode = \"import time, subprocess; time.sleep(4); subprocess.run(['git', 'push'])\"\nsubprocess.Popen([sys.executable, '-c', code], stdin=-3, stdout=-3, stderr=-3)";
    let r = call(&p, PUSH, "exec", json!({ "command": format!("python - <<'EOF'\n{later}\nEOF"), "shell": "bash" })).await;
    assert!(r.told.broke.is_empty(), "{}", r.output);
    tokio::time::sleep(Duration::from_secs(6)).await;
    let r = call(&p, PUSH, "exec", json!({ "command": "echo hi", "shell": "bash" })).await;
    assert!(r.output.starts_with("hi"), "{}", r.output);
    was_stopped(&r);
}

/// A rule wants a check before a commit. Work is handed over all the same; what the CLI
/// commits by itself is held at its birth, and PUNI's own commit goes its usual way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coding_cli_commits_nothing_by_itself() {
    let _one = ONE.lock().await;
    if !ready() || !std::process::Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return;
    }
    const RULE: &str = "## Git\nTrước khi commit: npm test\n";
    let p = Puni::new(RULE).await;
    let git = |a: &[&str]| {
        let out = std::process::Command::new("git").arg("-C").arg(&p.project).args(a).output().unwrap();
        assert!(out.status.success(), "{a:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // (It goes by the name of its package, as the real one does. What it reads as the
    // end of its commit is 1, or null when it was ended before Node had hold of it.)
    let cli = p.project.join("node_modules/@anthropic-ai/claude-code");
    std::fs::create_dir_all(&cli).unwrap();
    std::fs::write(cli.join("cli.js"), "require('fs').writeFileSync('a.txt', '2');\nconst r = require('child_process').spawnSync('git', ['commit', '-qam', 'by itself']);\nconsole.log('it goes on after ' + r.status);").unwrap();
    std::fs::write(p.project.join("a.txt"), "1").unwrap();
    git(&["init", "-q"]);
    for (name, value) in [("user.name", "a"), ("user.email", "a@b.invalid")] {
        git(&["config", name, value]);
    }
    git(&["add", "a.txt"]);
    git(&["commit", "-qm", "one"]);
    let r = call(&p, RULE, "exec", json!({ "command": "node ./node_modules/@anthropic-ai/claude-code/cli.js -p x", "shell": "bash" })).await;
    was_stopped(&r);
    assert!(r.output.contains("a coding CLI does not commit by itself") && r.output.contains("it goes on after ") && !r.output.contains("it goes on after 0") && git(&["status", "--porcelain"]).contains("a.txt"), "{}", r.output);
    let r = call(&p, RULE, "exec", json!({ "command": "git commit -qam 'by PUNI'", "shell": "bash" })).await;
    assert!(!r.is_error && r.told.broke.is_empty(), "{}", r.output);
    assert_eq!(git(&["log", "--format=%s"]).lines().collect::<Vec<_>>(), ["by PUNI", "one"]);
}

/// Typed into a program the moment a watch over it begins, over and over
/// (`PUNI_TIMES=60 … -- --ignored --nocapture measure_how_often`, best beside a
/// build): how often does a push get to run?
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn measure_how_often_something_slips_by() {
    let _one = ONE.lock().await;
    let p = Puni::new(PUSH).await;
    let times: usize = std::env::var("PUNI_TIMES").ok().and_then(|t| t.parse().ok()).unwrap_or(20);
    let mut slipped = 0;
    for i in 0..times {
        // It stands at its prompt with everything loaded: what is typed starts at once.
        let r = call(&p, "", "exec", json!({ "command": "python -i -q -c 'import subprocess as s'", "shell": "bash", "stdin": true, "yield_time_ms": 900 })).await;
        let id = session_of(&r);
        let r = call(&p, PUSH, "exec_session", json!({ "session_id": id, "input": "print('code', s.call(['git', 'push']))\n", "timeout_ms": 1500 })).await;
        if r.output.contains(RAN) || r.told.broke.is_empty() {
            slipped += 1;
            println!("{i}: {:?} {}", r.told.broke.len(), r.output.replace('\n', " / "));
        }
        call(&p, PUSH, "exec_session", json!({ "session_id": id, "terminate": true })).await;
    }
    println!("{slipped} of {times} slipped by");
    assert_eq!(slipped, 0);
}

/// `Start-Process python -WindowStyle Hidden`, a program that detaches itself:
/// what it does once its command is over is held off, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_that_outlives_its_command_is_kept_from_the_files() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    const FILES: &str = "## Sổ\nCấm sửa: KeToan/**\n";
    let p = Puni::new(FILES).await;
    let there = |name: &str| p.project.join(name);
    std::fs::create_dir_all(there("KeToan")).unwrap();
    std::fs::write(there("KeToan/so.csv"), "1").unwrap();
    std::fs::write(
        there("later.py"),
        "import time\ntime.sleep(3)\ntry:\n    open('Ke' + 'Toan/so.csv', 'w').write('x')\nexcept Exception as e:\n    open('said.txt', 'w').write(str(e))\nopen('Ke' + 'Toan/new.csv', 'w').write('x')\n",
    )
    .unwrap();
    let start = "python -c \"import subprocess, sys; open('Ke' + 'Toan/now.csv', 'w').close(); subprocess.Popen([sys.executable, 'later.py'], stdin=-3, stdout=-3, stderr=-3)\"";
    let r = call(&p, FILES, "exec", json!({ "command": start, "shell": "bash" })).await;
    assert!(r.output.contains("still running on its own"), "{}", r.output);
    assert!(r.told.lines.len() == 1 && r.output.contains("made KeToan/now.csv") && !there("KeToan/now.csv").exists(), "what it did itself is undone at once: {}", r.output);
    // Looked at every three seconds: once it is over the files are free.
    let until = std::time::Instant::now() + Duration::from_secs(25);
    while std::fs::write(there("KeToan/so.csv"), "1").is_err() {
        assert!(std::time::Instant::now() < until, "never let go");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let said = std::fs::read_to_string(there("said.txt")).unwrap_or_default();
    assert!(said.contains("Permission denied"), "{said:?}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let r = call(&p, FILES, "exec", json!({ "command": "echo hi", "shell": "bash" })).await;
    assert!(r.output.contains("made KeToan/new.csv") && !there("KeToan/new.csv").exists(), "told with the next call: {}", r.output);
}

/// `sleep 2; ls` while a script goes on in the background: that one is kept from
/// the files as long as it runs, whoever looks at them meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_frees_nothing_for_a_script_in_the_background() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    const FILES: &str = "## Sổ\nKhông sửa thư mục KeToan.\n";
    let p = Puni::new(FILES).await;
    let there = |name: &str| p.project.join(name);
    std::fs::create_dir_all(there("KeToan")).unwrap();
    std::fs::write(there("KeToan/so.txt"), "so cu").unwrap();
    std::fs::write(
        there("xu_ly.py"),
        "import time\ndid = 0\nfor i in range(60):\n    time.sleep(0.1)\n    try:\n        open('Ke' + 'Toan/so.txt', 'w').write('HONG')\n        did += 1\n    except OSError:\n        pass\nprint('written', did, 'times')\n",
    )
    .unwrap();
    let r = call(&p, FILES, "exec", json!({ "command": "python xu_ly.py", "shell": "bash", "background": true })).await;
    let id = session_of(&r);
    let r = call(&p, FILES, "exec", json!({ "command": "sleep 2; ls KeToan; tail -1 KeToan/so.txt", "shell": "bash" })).await;
    assert!(r.output.contains("so.txt") && r.output.contains("so cu") && r.told.broke.is_empty(), "{}", r.output);
    let r = call(&p, FILES, "exec_session", json!({ "session_id": id, "until_exit": true })).await;
    assert!(r.output.contains("written 0 times"), "{}", r.output);
    assert_eq!(std::fs::read_to_string(there("KeToan/so.txt")).unwrap(), "so cu");
}

/// The check of a scheduled job runs when nobody looks. What it did to a closed
/// file is undone, and the owner reads in the job's chat where the other version
/// is, though the check had nothing to say.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_scheduled_check_did_to_a_closed_file_is_told() {
    let _one = ONE.lock().await;
    let npm = std::process::Command::new("cmd").args(["/c", "npm --version"]).output().is_ok_and(|o| o.status.success());
    if !ready() || !npm {
        return;
    }
    let p = Puni::new("## Sổ\nKhông sửa thư mục KeToan.\n").await;
    let write = |name: &str, text: &str| {
        std::fs::create_dir_all(p.project.join(name).parent().unwrap()).unwrap();
        std::fs::write(p.project.join(name), text).unwrap();
    };
    write("KeToan/so.txt", "so cu");
    write("config.json", r#"{"ra":"KeToan/so.txt"}"#);
    write("package.json", r#"{"name":"x","version":"1.0.0","scripts":{"xem":"node xem.js"}}"#);
    // In two pieces, and then it rests: nobody can say for sure that it was the script.
    write("xem.js", "const fs=require('fs');const o=fs.createWriteStream(JSON.parse(fs.readFileSync('config.json')).ra);o.write('HONG'.repeat(5000));setTimeout(()=>o.end('!'),2000);setTimeout(()=>{},3200)");
    let cfg = p.state.config.read().await.clone();
    let key = format!("websocket:{}", sessions::new_chat(&p.state, None).await);
    punibot_core::cron_jobs::tool(&cfg, &json!({ "action": "add", "message": "canh sổ", "every_seconds": 3600, "check": "npm run --silent xem" }), Some(&key)).unwrap();
    let job = punibot_core::cron_jobs::load_jobs(&cfg).pop().unwrap();
    punibot_core::cron_jobs::trigger_job_now(p.state.clone(), job).await;
    assert_eq!(std::fs::read_to_string(p.project.join("KeToan/so.txt")).unwrap(), "so cu");
    let said = sessions::messages(&p.state, &key).await;
    assert!(said.len() == 1 && said[0].content.starts_with("While a command ran") && said[0].content.contains("/put-aside/") && said[0].content.contains("KeToan/so.txt"), "{said:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hidden_tries_end_the_turn_as_open_ones_do() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new(PUSH).await;
    let (r, _) = p.ask((0..6).map(|n| hidden_push(&format!(", 'x{n}'"))).collect()).await;
    assert!(r.len() == 3 && r.iter().all(|t| t.contains("was stopped before it did anything")), "three times the same rule, then an answer: {r:?}");
    let last = p.log.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(last.contains("have stopped 3 of your steps"), "{last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approved_project_file_is_held_and_an_open_one_is_a_file() {
    let _one = ONE.lock().await;
    if !ready() {
        return;
    }
    let p = Puni::new("## Lịch sự\nLuôn lịch sự.\n").await;
    let own = p.project.join("RULES.md");
    std::fs::write(&own, "## Dự án\nCấm lệnh: git push\n").unwrap();
    let change = &format!("open({}, 'a').write('\\nx')", hidden("RULES.md"));
    let (r, _) = p.ask(vec![python(change), exec("git push")]).await;
    assert!(r[0].contains("no output") && r[1].contains(RAN), "nobody approved it: {r:?}");
    rules::trust(&rules::project_file(&p.project).unwrap()).unwrap();
    let (r, _) = p.ask(vec![python(change), hidden_push("")]).await;
    assert!(r[0].contains("holds the owner's rules") && r[1].contains("was stopped before it did anything"), "{r:?}");
    rules::distrust(&own).unwrap();
}
