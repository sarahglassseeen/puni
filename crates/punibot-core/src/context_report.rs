//! What the next model request of a session would put into the context
//! window: the system prompt (split into its parts), tool schemas, the archived
//! summary and the history, with the same token estimates the turn uses to
//! decide when to compact (`context::estimate_tokens`, `messages_tokens`).
//!
//! Prompt and tools come from [`crate::prompt::fit`], like the turn's, so the
//! numbers stay true when the prompt changes or the window is small; only the
//! list entries inside a part (skill names, files) are measured on their own.

use serde_json::Value;
use std::sync::Arc;

use crate::context::{self, estimate_tokens, message_tokens, wire_from};
pub use crate::prompt::PartKind;
use crate::runner::model_chain_for;
use crate::state::AppState;
use crate::tools::tool_definitions_for_scope;

#[derive(Debug, Clone)]
pub struct PromptPart {
    pub kind: PartKind,
    pub tokens: usize,
    /// Named pieces of the part (file names, skill names) with their tokens.
    pub items: Vec<(String, usize)>,
}

/// Real usage reported by the provider for the latest model call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LastRequest {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub context_window_tokens: i64,
    pub at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct HistoryRole {
    /// "user" | "assistant" | "tool"
    pub role: String,
    pub messages: usize,
    pub tokens: usize,
}

#[derive(Debug, Clone)]
pub struct ContextReport {
    pub session_key: String,
    pub temporary: bool,
    pub provider: String,
    pub model: String,
    pub preset: String,
    pub context_window: usize,
    pub max_output: usize,
    /// Tokens the turn allows for prompt + tools + history (`context::input_budget`).
    pub input_budget: usize,
    /// System prompt without the archived summary.
    pub system_tokens: usize,
    pub prompt_parts: Vec<PromptPart>,
    /// The checkpoint that stands for the archived part (the first message).
    pub archive_tokens: usize,
    /// Stored messages the summary replaces.
    pub archived_messages: usize,
    pub tools_tokens: usize,
    /// Tool names with the tokens of their schema, largest first.
    pub tools: Vec<(String, usize)>,
    pub history_tokens: usize,
    pub history_messages: usize,
    pub history_roles: Vec<HistoryRole>,
    /// system + archive + tools + history.
    pub total_tokens: usize,
    /// The next turn would compact the history first.
    pub over_budget: bool,
    /// Messages the turn would drop to fit, if compaction did not help.
    pub trimmed_messages: usize,
    pub last_request: Option<LastRequest>,
}

impl ContextReport {
    /// Share of the context window used by the next request (0..=1, may exceed 1).
    pub fn used_share(&self) -> f32 {
        if self.context_window == 0 {
            0.0
        } else {
            self.total_tokens as f32 / self.context_window as f32
        }
    }
}

/// `(file, tokens)` for the `## FILE` sections of the instruction part
/// (project instruction files, SOUL.md, USER.md) and the `# Project` note.
fn instruction_items(text: &str) -> Vec<(String, usize)> {
    let mut starts: Vec<(usize, String)> = Vec::new();
    let mut at = 0usize;
    for line in text.split_inclusive('\n') {
        let name = line.trim_end();
        let is_file = name.strip_prefix("## ").is_some_and(|f| !f.contains(' ') && (f.ends_with(".md") || f.starts_with('.') || f.contains('/')));
        if is_file && (at == 0 || text[..at].ends_with("\n\n")) {
            starts.push((at, name.trim_start_matches("## ").to_string()));
        } else if name == "# Project" && (at == 0 || text[..at].ends_with("\n\n")) {
            starts.push((at, "Project".to_string()));
        }
        at += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, (at, f))| {
            let end = starts.get(i + 1).map(|(e, _)| *e).unwrap_or(text.len());
            (f.to_string(), estimate_tokens(&text[*at..end]))
        })
        .collect()
}

fn last_request_from(event: &Value) -> Option<LastRequest> {
    let u = event.get("request_usage")?;
    let int = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    Some(LastRequest {
        prompt_tokens: int(u, "prompt_tokens"),
        completion_tokens: int(u, "completion_tokens"),
        cached_tokens: int(u, "cached_tokens"),
        cache_write_tokens: int(u, "cache_write_tokens"),
        context_window_tokens: int(event, "context_window_tokens"),
        at_ms: int(event, "created_at_ms"),
    })
}

/// Builds the report for `session_key` (a stored, temporary or not yet created chat).
pub async fn context_report(state: &Arc<AppState>, session_key: &str) -> ContextReport {
    let cfg = state.config.read().await.clone();
    let chat_id = crate::events::chat_id_from_key(session_key).to_string();
    let temporary = state.temporary_chats.read().await.contains_key(&chat_id);
    let scope = state.resolve_session_scope(session_key, &chat_id).await;

    let temp = temporary.then_some(chat_id.as_str());
    let (mut history, archive) = context::load(state, session_key, temp).await;
    let last_event = if temporary {
        let chats = state.temporary_chats.read().await;
        let last = chats.get(&chat_id).and_then(|t| {
            t.thread_events.iter().rev().find(|e| {
                e.get("event").and_then(Value::as_str) == Some("model_request")
                    && e.get("phase").and_then(Value::as_str) == Some("completed")
            })
        });
        last.cloned()
    } else {
        state.db.lock().unwrap().last_model_request_event(session_key)
    };

    let preset = crate::chat_model::of_chat(state, session_key);
    // The chat's thinking level changes the room the model may answer in.
    let effort = crate::effort::of_chat(state, session_key);
    let mut chain = model_chain_for(&cfg, preset.as_deref(), effort.as_deref());
    let primary = chain.swap_remove(crate::runner::lead(&chain));
    let goal = if temporary { None } else { crate::goals::read_goal(state, session_key) };
    let local = session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
    let face = crate::mood::active() && local;
    let asks = crate::ask_user::offered(session_key);
    let mut tools = tool_definitions_for_scope(state, &cfg, Some(&scope)).await;
    // Nothing of the owner's memory goes into a group (`agent::begin`).
    let group = crate::channels::company(state, &cfg, session_key) == crate::channels::Company::Group;
    if group {
        tools.retain(|t| t.pointer("/function/name").and_then(Value::as_str) != Some("memory"));
    }
    if !temporary {
        tools.extend(crate::goals::tool_definitions());
    }
    if asks {
        tools.extend([crate::ask_user::tool_definition(), crate::plan_mode::tool_definition()]);
    }
    let guard = crate::rules::Settings::load(&cfg).guard_for(crate::rules::in_app(session_key), Some(std::path::Path::new(&scope.project_path)));
    // The same tools in front as a turn has them (`agent::begin`).
    let mut must = crate::agent::in_front(state, session_key, &[]);
    let mut also = |on: bool, names: &[&'static str]| names.iter().filter(|_| on).for_each(|n| if !must.contains(n) { must.push(n) });
    also(local && crate::plan_mode::is_on(state, session_key), &["present_plan"]);
    also(goal.as_ref().is_some_and(crate::goals::Goal::is_active), &["create_goal", "update_goal"]);
    let opts = crate::prompt::Options {
        include_memory: !temporary,
        memory: group.then_some(crate::prompt::Memory::Group),
        goal_guidance: crate::goals::runtime_guidance(goal.as_ref(), false),
        face,
        voice: crate::tts::can_speak(&cfg.tts) && local,
        can_ask: asks,
        mcp: crate::prompt::mcp_note(state).await,
        model: crate::prompt::model_name(&primary),
        lean: None,
        must: must.clone(),
        rules: guard.as_ref().map(|g| g.prompt()),
        closed: guard.as_ref().and_then(|g| g.closed.clone()),
    };
    let budget = context::input_budget(&primary);
    // The same split as a turn makes (`agent::begin`): what waits behind
    // tool_search is not sent.
    let tools = crate::tools::offer(tools, crate::tools::is_code_project(&scope.project_path), &must, crate::tools::mcp_deferred(state).await).core;
    let crate::prompt::Fixed { parts: segments, tools, tokens } = crate::prompt::fit(&cfg, &scope, opts, tools, budget);
    let system_tokens = estimate_tokens(&crate::prompt::join(&segments));
    let tools_tokens = tokens - system_tokens;

    let mut prompt_parts: Vec<PromptPart> = Vec::new();
    for crate::prompt::Part { kind, text } in segments {
        let items = match kind {
            PartKind::Instructions => instruction_items(&text),
            PartKind::ActiveSkills => text.split("## Skill: ").skip(1).map(|s| (s.lines().next().unwrap_or("").trim().to_string(), estimate_tokens(s))).collect(),
            PartKind::Skills => text.lines().filter_map(|l| Some((l.strip_prefix("- ")?, estimate_tokens(l)))).map(|(l, n)| (l.split(": ").next().unwrap_or(l).to_string(), n)).collect(),
            _ => Vec::new(),
        };
        let tokens = estimate_tokens(&text);
        match prompt_parts.iter_mut().find(|p| p.kind == kind) {
            Some(same) => {
                same.tokens += tokens;
                same.items.extend(items);
            }
            None => prompt_parts.push(PromptPart { kind, tokens, items }),
        }
    }
    let mut tool_sizes: Vec<(String, usize)> = tools
        .iter()
        .map(|t| {
            let name = t.pointer("/function/name").and_then(Value::as_str).unwrap_or("?").to_string();
            (name, estimate_tokens(&t.to_string()))
        })
        .collect();
    tool_sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // History after the archived part, repaired like the turn does.
    crate::rules::notes::leave_out_old(&mut history, guard.as_ref());
    let archive = archive.sent_to(&primary);
    let mut wire = wire_from(&history, &archive, face, context::thinks_as(&primary).as_deref());
    let archive_tokens = if archive.summary.trim().is_empty() || wire.is_empty() { 0 } else { message_tokens(&wire.remove(0)) };
    let mut history_roles: Vec<HistoryRole> = Vec::new();
    for m in &wire {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("other").to_string();
        let tokens = message_tokens(m);
        match history_roles.iter_mut().find(|r| r.role == role) {
            Some(r) => {
                r.messages += 1;
                r.tokens += tokens;
            }
            None => history_roles.push(HistoryRole { role, messages: 1, tokens }),
        }
    }
    let history_tokens = context::messages_tokens(&wire);

    let fixed = system_tokens + archive_tokens + tools_tokens;
    let total_tokens = fixed + history_tokens;
    let over_budget = total_tokens > context::budget(&primary).compact_at;
    let trimmed_messages = if total_tokens > budget { context::squeeze(&mut wire.clone(), fixed, budget, &mut context::Meter::new(&primary)) } else { 0 };

    ContextReport {
        session_key: session_key.to_string(),
        temporary,
        provider: primary.provider_name.clone(),
        model: primary.model.clone(),
        preset: primary.preset_name.clone(),
        context_window: primary.context_window_tokens as usize,
        max_output: primary.max_tokens as usize,
        input_budget: budget,
        system_tokens,
        prompt_parts,
        archive_tokens,
        archived_messages: archive.upto.min(history.len()),
        tools_tokens,
        tools: tool_sizes,
        history_tokens,
        history_messages: wire.len(),
        history_roles,
        total_tokens,
        over_budget,
        trimmed_messages,
        last_request: last_event.as_ref().and_then(last_request_from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::{DbStore, StoredMessage};
    use serde_json::json;
    use std::path::PathBuf;

    fn msg(role: &str, content: &str) -> StoredMessage {
        StoredMessage {
            role: role.into(),
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            media: None,
            created_at_ms: 1,
            unseen: None,
        }
    }

    fn temp_state() -> (Arc<AppState>, PathBuf) {
        let root = std::env::temp_dir().join(format!("punibot-ctx-{}", uuid::Uuid::new_v4().simple()));
        let ws = root.join("workspace");
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "Always answer in haiku.\n\n---\n\nEven about code.").unwrap();
        std::fs::write(ws.join("SOUL.md"), "Curious and calm.").unwrap();
        std::fs::write(ws.join("memory").join("MEMORY.md"), "The user likes tea.").unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
        cfg.agents.defaults.model = "fake-model".into();
        cfg.agents.defaults.provider = "custom".into();
        let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
        (AppState::new(cfg, db), root)
    }

    #[tokio::test]
    async fn report_splits_prompt_and_counts_history() {
        let (state, root) = temp_state();
        let key = "websocket:ctx-test";
        {
            let db = state.db.lock().unwrap();
            db.ensure_session(key, None, None).unwrap();
            for (role, text) in [("user", "old question"), ("assistant", "old answer"), ("user", "hello"), ("assistant", "hi there")] {
                db.append_message(key, &msg(role, text)).unwrap();
            }
            db.update_metadata(key, |m| {
                m.insert("archived_summary".into(), json!("They talked about tea.\n\n---\n\nAnd biscuits."));
                m.insert("archived_upto".into(), json!(2));
            })
            .unwrap();
            let ev = json!({ "event": "model_request", "phase": "completed", "created_at_ms": 42,
                             "request_usage": { "prompt_tokens": 1200, "completion_tokens": 80, "cached_tokens": 600, "cache_write_tokens": 0 },
                             "context_window_tokens": 65536 });
            db.append_thread_event(key, Some("t1"), 1, &ev, 42).unwrap();
        }

        let r = context_report(&state, key).await;
        let kinds: Vec<PartKind> = r.prompt_parts.iter().map(|p| p.kind).collect();
        assert_eq!(kinds.first(), Some(&PartKind::Identity));
        for k in [PartKind::Instructions, PartKind::ToolNotes, PartKind::Memory] {
            assert!(kinds.contains(&k), "missing {k:?} in {kinds:?}");
        }
        // Parts come in prompt order, each once.
        let mut dedup = kinds.clone();
        dedup.dedup();
        assert_eq!(dedup, kinds);
        let instr = r.prompt_parts.iter().find(|p| p.kind == PartKind::Instructions).unwrap();
        let files: Vec<&str> = instr.items.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(files, ["SOUL.md", "AGENTS.md"]);
        // Text with a rule of its own stays whole.
        assert!(instr.tokens > estimate_tokens("## AGENTS.md\n\nAlways answer in haiku."));

        assert!(r.archive_tokens > estimate_tokens("They talked about tea."));
        assert_eq!(r.archived_messages, 2);
        assert_eq!(r.history_messages, 2);
        assert_eq!(r.history_roles.iter().map(|h| h.messages).sum::<usize>(), 2);
        assert!(r.tools.iter().any(|(n, _)| n == "read_file"));
        assert!(r.tools.windows(2).all(|w| w[0].1 >= w[1].1));
        assert!(r.tools_tokens > 0);
        assert_eq!(r.total_tokens, r.system_tokens + r.archive_tokens + r.tools_tokens + r.history_tokens);
        let parts_sum: usize = r.prompt_parts.iter().map(|p| p.tokens).sum();
        // Parts add up to the system prompt, give or take the separators.
        assert!(parts_sum <= r.system_tokens + 2 && parts_sum + 4 * r.prompt_parts.len() >= r.system_tokens, "{parts_sum} vs {}", r.system_tokens);
        assert!(!r.over_budget);
        assert_eq!(
            r.last_request,
            Some(LastRequest { prompt_tokens: 1200, completion_tokens: 80, cached_tokens: 600, cache_write_tokens: 0, context_window_tokens: 65536, at_ms: 42 })
        );
        assert!(r.context_window > 0 && r.input_budget < r.context_window);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_small_window_overflows_with_history_and_not_by_itself() {
        let (state, root) = temp_state();
        state.config.write().await.agents.defaults.context_window_tokens = 1_000;
        let r = context_report(&state, "websocket:never-used").await;
        assert_eq!(r.history_messages, 0);
        assert_eq!(r.archive_tokens, 0);
        assert!(r.last_request.is_none());
        // The turn sends the short prompt there, so there is nothing to complain about yet.
        assert!(!r.over_budget && r.trimmed_messages == 0, "{}", r.total_tokens);
        let key = "websocket:long";
        {
            let db = state.db.lock().unwrap();
            db.ensure_session(key, None, None).unwrap();
            for i in 0..30 {
                db.append_message(key, &msg(if i % 2 == 0 { "user" } else { "assistant" }, &"a few words ".repeat(40))).unwrap();
            }
        }
        let r = context_report(&state, key).await;
        assert!(r.over_budget && r.trimmed_messages > 0, "{}", r.total_tokens);
        let _ = std::fs::remove_dir_all(root);
    }
}
