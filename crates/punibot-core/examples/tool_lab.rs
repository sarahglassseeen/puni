//! Tries tool calls, answers and rules by hand, without a model.
//!
//! `PUNIBOT_HOME=<scratch folder> tool_lab <folder> [RULES.md] < lines.jsonl`
//!
//! Every line is one JSON object, and its result is printed:
//! - `{"tool": "exec", "args": {"command": "git push"}}` runs the call in the
//!   folder as the agent would: the arguments are put right first, the rules
//!   may refuse it or want to ask. `"dry": true` only says what the rules do,
//!   `"unread": true` runs it as if reading it had found nothing.
//! - `{"answer": "…", "asked": "…"}` holds an answer to the rules: `mended` is
//!   what code makes of it, `broken` what it sends back for, `forced` what is
//!   shown when that did not help. `"before": ["…"]` are earlier messages of the
//!   user, the newest first, `"outside": true` stands for a chat channel.
//! - `"asked"` is what the owner said last, for a call too: "trừ khi tôi yêu
//!   cầu". `"customer": true`: somebody in a chat channel said it.
//! - `{"read": true}` prints how every line of the rules is dealt with.

use punibot_core::rules::{self, Spot};
use punibot_core::tools::{repair, tool_definitions_for_scope, ToolCtx};
use punibot_core::{config, db::DbStore, state::AppState, state::WorkspaceScope};
use serde_json::{json, Value};
use std::io::BufRead;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = args.first().expect("tool_lab <folder> [RULES.md] < lines.jsonl");
    assert!(std::env::var("PUNIBOT_HOME").is_ok_and(|h| !h.trim().is_empty()), "set PUNIBOT_HOME to a scratch folder: this must never touch the real data");
    let list = args.get(1).map(|p| rules::parse(&rules::read_rule_file(std::path::Path::new(p)).expect("the rule file").unwrap_or_default(), "RULES.md")).unwrap_or_default();
    let list = rules::in_project(list, args.first().map(std::path::Path::new));
    let cfg = config::Config::default();
    let scope = WorkspaceScope::new(folder, false);
    let state = AppState::new(cfg.clone(), DbStore::open(&config::data_dir().join("tool-lab.sqlite3")).expect("database"));
    let defs = tool_definitions_for_scope(&state, &cfg, Some(&scope)).await;
    let mut guard = rules::Settings { rules: list.clone(), ..Default::default() }.guard(true);
    for (n, line) in std::io::stdin().lock().lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()).enumerate() {
        let v: Value = match serde_json::from_str(line.trim_start_matches('\u{feff}')) {
            Ok(v) => v,
            Err(e) => {
                println!("{}: not JSON: {e}", n + 1);
                continue;
            }
        };
        let asked = v["asked"].as_str().unwrap_or("");
        let mut list = list.clone();
        for r in &mut list {
            r.hear(if v["customer"].as_bool() == Some(true) { "" } else { asked });
        }
        // (What he orders in this line is open for it. `Settings::guard` takes the
        // project away from the rules, so they are laid in here.)
        let closed = rules::Closed::of(&list);
        if let Some(g) = &mut guard {
            (g.rules, g.closed) = (list.clone(), closed.clone());
        }
        if v["read"].as_bool() == Some(true) {
            for r in &list {
                println!("## {}", r.title);
                for l in r.readings() {
                    let hint = if l.hint.is_empty() { String::new() } else { format!(" ({})", l.hint) };
                    println!("  [{:?}] {} => {}{hint}", l.reading, l.text, rules::deals_with(&l, false));
                }
            }
            if let Some(Ok(Some(text))) = args.get(1).map(|p| rules::read_rule_file(std::path::Path::new(p))) {
                for w in rules::lint(&text) {
                    println!("  ! {w}");
                }
            }
        } else if let Some(answer) = v["answer"].as_str() {
            let before: Vec<String> = v["before"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
            let asked = rules::reply::Asked { now: asked, before: &before, outside: v["outside"].as_bool() == Some(true) };
            let j = rules::reply::judge(answer, &list, asked, Spot::Answer);
            let wrong: Vec<Value> = j.wrong.iter().map(|w| json!({ "rule": w.rule, "quote": w.quote, "problem": w.problem })).collect();
            let forced = (!wrong.is_empty()).then(|| rules::forced(answer, &list, asked)).map(|f| json!({ "text": f.text, "left": f.left.len() }));
            println!("{}: {}", n + 1, json!({ "mended": (j.text != answer).then_some(&j.text), "broken": wrong, "forced": forced }));
        } else if let Some(name) = v["tool"].as_str() {
            let raw = v["args"].as_str().map(str::to_string).unwrap_or_else(|| v["args"].to_string());
            let p = repair::prepare(&defs, name, &raw, false);
            if p.name != name || p.args != v["args"] {
                println!("{}: runs as {} {}", n + 1, p.name, p.args);
            }
            if let Some(e) = &p.error {
                println!("{}: {e}", n + 1);
                continue;
            }
            if let Some(w) = rules::veto(&list, &p.name, &p.args, &scope).filter(|_| v["unread"] != json!(true)) {
                println!("{}: {}", n + 1, rules::refusal(&w));
                continue;
            }
            if let Some(w) = rules::ask_first(&list, &p.name, &p.args, &scope) {
                println!("{}: asks the owner first: {}", n + 1, rules::asks_because(&w));
            }
            if v["dry"].as_bool() == Some(true) {
                println!("{}: may run", n + 1);
                continue;
            }
            let cx = ToolCtx { state: &state, cfg: &cfg, scope: &scope, session_key: "websocket:tool-lab", chat_id: "tool-lab", reader: "websocket:tool-lab", cancel: None, wakes: false, approved: true, closed: closed.as_ref(), net: None };
            let r = rules::net::run(cx, guard.as_ref(), &format!("call{n}"), &p.name, &p.args).await;
            for text in &r.told.notices {
                println!("{}: notice: {text}", n + 1);
            }
            let shown = rules::withheld(&list, &p.name, &r.output, &scope).unwrap_or(r.output);
            println!("{}: {}{shown}", n + 1, if r.is_error { "(error) " } else { "" });
        } else {
            println!("{}: neither tool, answer nor read", n + 1);
        }
    }
}
