//! Prints what a model gets at the start of a turn in a folder: the system
//! prompt and the tools, each with its size.
//!
//! `PUNIBOT_HOME=<scratch folder> cargo run -p punibot-core --example show_prompt -- [folder] [lean]`

use punibot_core::context::estimate_tokens;
use punibot_core::{agent_defs, ask_user, goals, plan_mode, prompt, tools};
use punibot_core::{config::Config, db::DbStore, state::AppState, state::WorkspaceScope};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = args.first().cloned().unwrap_or_else(|| std::env::current_dir().unwrap().to_string_lossy().to_string());
    let mut cfg = Config::default();
    let home = punibot_core::config::data_dir();
    let ws = home.join("workspace");
    punibot_core::config::ensure_bootstrap_files(&ws);
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    let state = AppState::new(cfg.clone(), DbStore::open(&std::env::temp_dir().join("show-prompt.sqlite3")).unwrap());
    let scope = WorkspaceScope::new(&folder, false);
    let opts = prompt::Options { include_memory: true, can_ask: true, model: "a model".into(), lean: args.get(1).is_some_and(|a| a == "lean").then_some(1_500), ..Default::default() };
    for round in ["first", "second"] {
        let t = std::time::Instant::now();
        let _ = (prompt::build(&cfg, &scope, &opts), tools::tool_definitions_for_scope(&state, &cfg, Some(&scope)).await);
        eprintln!("{round} time: {} ms", t.elapsed().as_millis());
    }
    let mut total = 0;
    for p in prompt::parts(&cfg, &scope, &opts) {
        let n = estimate_tokens(&p.text);
        total += n;
        println!("===== {:?} ({n} tokens)\n{}\n", p.kind, p.text);
    }
    println!("===== system prompt: {total} tokens\n");
    let mut defs = tools::tool_definitions_for_scope(&state, &cfg, Some(&scope)).await;
    defs.extend(goals::tool_definitions());
    defs.extend([ask_user::tool_definition(), plan_mode::tool_definition()]);
    let mut total = 0;
    for d in &defs {
        let n = estimate_tokens(&d.to_string());
        total += n;
        println!("--- {} ({n})\n{}", d["function"]["name"].as_str().unwrap_or("?"), serde_json::to_string_pretty(&d["function"]).unwrap());
    }
    println!("===== {} tools: {total} tokens\n", defs.len());
    for a in agent_defs::all(std::path::Path::new(&folder), &home) {
        println!("===== agent {} ({} tokens)", a.name, estimate_tokens(&prompt::for_agent(&cfg, &scope, &a, "a model")));
    }
}
