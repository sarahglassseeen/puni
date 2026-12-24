//! Prints what a model gets at the start of a turn in a folder: the system
//! prompt and the tools, each with its size.
//!
//! `PUNIBOT_HOME=<scratch folder> cargo run -p punibot-core --example show_prompt -- [folder] [lean] [app]`
//!
//! With a `config.json` in that folder its settings are used (copy the real
//! one there to measure what the app sends); `app` adds what a chat of the app
//! gets while the mascot and the voice are on.

use punibot_core::context::estimate_tokens;
use punibot_core::{agent_defs, ask_user, goals, plan_mode, prompt, tools};
use punibot_core::{config::Config, db::DbStore, state::AppState, state::WorkspaceScope};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = args.first().cloned().unwrap_or_else(|| std::env::current_dir().unwrap().to_string_lossy().to_string());
    let home = punibot_core::config::data_dir();
    let cfg = if punibot_core::config::config_path().is_file() {
        punibot_core::config::load_config()
    } else {
        let mut cfg = Config::default();
        let ws = home.join("workspace");
        punibot_core::config::ensure_bootstrap_files(&ws);
        cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
        cfg
    };
    let app = args.iter().any(|a| a == "app");
    let state = AppState::new(cfg.clone(), DbStore::open(&std::env::temp_dir().join("show-prompt.sqlite3")).unwrap());
    if app {
        punibot_core::mood::set_active(true);
    }
    let scope = WorkspaceScope::new(&folder, false);
    let guard = punibot_core::rules::Settings::load(&cfg).guard_for(true, Some(std::path::Path::new(&folder)));
    let opts = prompt::Options {
        include_memory: true,
        can_ask: true,
        face: app,
        voice: app && punibot_core::tts::can_speak(&cfg.tts),
        mcp: prompt::mcp_note(&state).await,
        model: "a model".into(),
        lean: args.iter().any(|a| a == "lean").then_some(1_500),
        rules: guard.as_ref().map(|g| g.prompt()),
        closed: guard.as_ref().and_then(|g| g.closed.clone()),
        ..Default::default()
    };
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
    // What a request carries; the rest waits behind tool_search (`tools::offer`).
    let offer = tools::offer(defs, tools::is_code_project(&folder), &[], tools::mcp_deferred(&state).await);
    let mut total = 0;
    for d in &offer.core {
        let n = estimate_tokens(&d.to_string());
        total += n;
        println!("--- {} ({n})\n{}", d["function"]["name"].as_str().unwrap_or("?"), serde_json::to_string_pretty(&d["function"]).unwrap());
    }
    println!("===== {} tools sent: {total} tokens\n", offer.core.len());
    let held: Vec<String> = offer.deferred.iter().map(|d| format!("{} ({})", d["function"]["name"].as_str().unwrap_or("?"), estimate_tokens(&d.to_string()))).collect();
    println!("===== {} tools behind tool_search: {}\n", held.len(), held.join(", "));
    for a in agent_defs::all(std::path::Path::new(&folder), &home) {
        println!("===== agent {} ({} tokens)", a.name, estimate_tokens(&prompt::for_agent(&cfg, &scope, &a, "a model", None, None)));
    }
}
