//! Runs the agent in a folder without a window and writes down what it did:
//! every step, what came back, tokens and time. For measuring a change to the
//! agent; `scripts/lab/run.py` runs many tasks at once and checks the results.
//!
//! `PUNIBOT_HOME=<scratch folder with a config.json> agent_lab <folder> <out.json> <prompt file>...`
//!
//! Several prompt files are messages of one chat, one after the other. Nobody
//! is there: a question is answered with its recommended option, a permission
//! is given once, a plan is accepted, and each of them is counted.
//! `LAB_SECS` ends the run after so many seconds and still writes the report,
//! so what it hung on can be read.

use punibot_core::agent::{admit_and_wait, TurnInput, TurnRequest};
use punibot_core::coding::approval;
use punibot_core::{ask_user, config, db::DbStore, events, plan_mode, state::AppState, state::WorkspaceScope};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Answers what waits for the user, and notes it.
async fn stand_in(chat: String, asked: Arc<Mutex<Vec<Value>>>) {
    loop {
        for w in approval::pending(&chat) {
            asked.lock().unwrap().push(json!({ "kind": "permission", "tool": w.tool, "what": w.summary, "why": w.why }));
            approval::answer(&w.id, approval::Answer::Once);
        }
        for q in ask_user::pending(&chat) {
            asked.lock().unwrap().push(json!({ "kind": "question", "what": q.questions.iter().map(|x| x.question.clone()).collect::<Vec<_>>() }));
            let picks = q.questions.iter().map(|x| ask_user::Picked { options: vec![x.options.iter().position(|o| o.recommended).unwrap_or(0)], ..Default::default() }).collect();
            ask_user::answer(&q.id, picks);
        }
        for p in plan_mode::pending(&chat) {
            asked.lock().unwrap().push(json!({ "kind": "plan", "what": p.title }));
            plan_mode::answer(&p.id, plan_mode::Decision::Start, "");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [folder, out, prompts @ ..] = &args[..] else { panic!("agent_lab <folder> <out.json> <prompt file>...") };
    assert!(std::env::var("PUNIBOT_HOME").is_ok_and(|h| !h.trim().is_empty()), "set PUNIBOT_HOME to a scratch folder: this must never touch the real data");
    let home = config::data_dir();
    let mut cfg = config::load_config();
    let ws = home.join("workspace");
    config::ensure_bootstrap_files(&ws);
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    let scope = WorkspaceScope::new(folder, true);
    let state = AppState::new(cfg, DbStore::open(&home.join("lab.sqlite3")).expect("database"));
    let chat = "lab".to_string();
    let key = events::local_session_key(&chat);

    let asked = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(stand_in(chat.clone(), asked.clone()));
    let seen: Arc<Mutex<Vec<Value>>> = Default::default();
    let mut bus = state.subscribe();
    let log = seen.clone();
    let began = Instant::now();
    tokio::spawn(async move {
        loop {
            match bus.recv().await {
                Ok(e) => {
                    let kind = e.payload["event"].as_str().unwrap_or("").to_string();
                    if matches!(kind.as_str(), "message" | "model_request" | "file_edit" | "turn_end" | "stream_end" | "stream_reset") {
                        let mut p = e.payload.clone();
                        p["at_ms"] = json!(began.elapsed().as_millis() as u64);
                        log.lock().unwrap().push(p);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
    });

    let mut turns = Vec::new();
    let limit = std::env::var("LAB_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(3600);
    for file in prompts {
        let text = std::fs::read_to_string(file).expect("prompt file").trim_start_matches('\u{feff}').trim().to_string();
        let started = Instant::now();
        let req = TurnRequest::local(&chat, &key, TurnInput::user(text.clone(), vec![], vec![]), scope.clone(), false);
        let left = Duration::from_secs(limit).saturating_sub(began.elapsed());
        let Ok(r) = tokio::time::timeout(left, admit_and_wait(&state, req)).await else {
            turns.push(json!({ "prompt": text, "outcome": "time is up", "answer": "", "failure": "time is up", "ms": started.elapsed().as_millis() as u64 }));
            break;
        };
        let r = r.expect("no other turn runs here");
        turns.push(json!({ "prompt": text, "outcome": r.outcome, "answer": r.text, "failure": r.failure, "ms": started.elapsed().as_millis() as u64 }));
    }
    // Work behind the scenes (titles, the journal) books its tokens too.
    tokio::time::sleep(Duration::from_millis(400)).await;

    let events = std::mem::take(&mut *seen.lock().unwrap());
    let mut steps = Vec::new();
    let mut notices = Vec::new();
    for e in events.iter().filter(|e| e["event"] == "message") {
        if e["kind"] == "notice" {
            notices.push(e["text"].clone());
        }
        for t in e["tool_events"].as_array().into_iter().flatten().filter(|t| t["status"] != "running") {
            steps.push(json!({ "name": t["name"], "hint": e["text"], "status": t["status"], "ms": e["created_at_ms"].as_i64().unwrap_or(0) - t["started_ms"].as_i64().unwrap_or(0) }));
        }
    }
    // What was running when the time was up.
    let done: std::collections::HashSet<String> = events.iter().flat_map(|e| e["tool_events"].as_array().into_iter().flatten()).filter(|t| t["status"] != "running").map(|t| t["id"].to_string()).collect();
    let open: Vec<Value> = events.iter().filter(|e| e["event"] == "message").flat_map(|e| e["tool_events"].as_array().into_iter().flatten().map(move |t| (e, t))).filter(|(_, t)| t["status"] == "running" && !done.contains(&t["id"].to_string())).map(|(e, t)| json!({ "name": t["name"], "hint": e["text"], "at_ms": e["at_ms"] })).collect();
    let requests = events.iter().filter(|e| e["event"] == "model_request" && e["phase"] == "completed").count();
    let db = state.db.lock().unwrap();
    let usage: Vec<Value> = db
        .usage_rows_since("2000-01-01")
        .unwrap_or_default()
        .iter()
        .map(|u| json!({ "source": u.source, "model": u.model, "calls": u.requests, "input": u.input_tokens, "output": u.output_tokens, "cached": u.cache_read_tokens }))
        .collect();
    let messages: Vec<Value> = db.get_messages(&key).unwrap_or_default().iter().map(|m| json!({ "role": m.role, "name": m.name, "content": m.content, "tool_calls": m.tool_calls })).collect();
    let report = json!({ "turns": turns, "requests": requests, "steps": steps, "open": open, "asked": *asked.lock().unwrap(), "notices": notices, "usage": usage, "messages": messages });
    std::fs::write(out, serde_json::to_string_pretty(&report).unwrap()).expect("report");
    // Commands left running (a dev server) end with the process: their job
    // objects are closed.
    std::process::exit(0);
}
