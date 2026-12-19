//! One round of tool calls. Every call is put right, checked (hooks, what the
//! caller forbids, the approval mode), its files are backed up, and it runs;
//! neighbouring calls that only look run at the same time. The main agent and
//! its subagents share this, so that neither has a way around the rules.

use futures_util::StreamExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

use crate::coding::approval::{self, Decision};
use crate::config::Config;
use crate::context::INTERRUPTED_TOOL_RESULT;
use crate::providers::{stopped, ToolCall};
use crate::state::{AppState, WorkspaceScope};
use crate::tools::repair::{self, Prepared};
use crate::tools::{execute_tool, ToolCtx, ToolExecutionResult};

/// Calls that only look and run side by side.
const AT_ONCE: usize = 8;

/// Who is working and what its calls may do.
#[derive(Clone, Copy)]
pub struct Worker<'a> {
    pub state: &'a Arc<AppState>,
    pub cfg: &'a Config,
    pub scope: &'a WorkspaceScope,
    pub session_key: &'a str,
    pub chat_id: &'a str,
    /// Checkpoints are kept under this turn (a subagent's: the turn that started it).
    pub turn_id: &'a str,
    /// What started the turn, shown in the list of checkpoints.
    pub prompt: &'a str,
    /// Whose context the results go into: the session, or a subagent's task id.
    pub reader: &'a str,
    /// The tools that were offered.
    pub tools: &'a [Value],
    /// The user is there and can answer a question.
    pub can_ask: bool,
    pub temporary: bool,
    /// Commands that end in the background report to the chat.
    pub wakes: bool,
    /// Characters all results of one round may have together.
    pub round_chars: usize,
}

/// What became of one call.
#[derive(Debug)]
pub struct Done {
    /// The call's id in the conversation.
    pub id: String,
    /// The tool's real name and the arguments it got.
    pub name: String,
    pub args: Value,
    pub output: String,
    pub is_error: bool,
    /// False when it never started: refused, unreadable, stopped.
    pub ran: bool,
    pub images: Vec<String>,
    pub file_edits: Vec<Value>,
    /// Files a shell command changed that the conversation had read.
    pub touched: Vec<PathBuf>,
}

/// The loop that asked for the round.
#[async_trait::async_trait]
pub trait Host: Send + Sync {
    /// The call is about to run.
    async fn started(&self, id: &str, name: &str, args: &Value);
    async fn finished(&self, done: &Done);
    /// Tools the loop runs itself (goals, questions to the user); `None` for
    /// everything else.
    async fn own(&self, _id: &str, _name: &str, _args: &Value) -> Option<ToolExecutionResult> {
        None
    }
    /// Why this call may not run here, if it may not.
    fn refuses(&self, _name: &str, _args: &Value) -> Option<String> {
        None
    }
    /// What the owner's rules say about the calls of a round, all at once
    /// (`crate::rules`): for each, why it may not run. Empty: nothing to say.
    async fn vetoes(&self, _calls: &[(&str, &Value)]) -> Vec<Option<String>> {
        Vec::new()
    }
}

/// Puts the calls of a reply right, also in the reply itself: the history must
/// hold names and arguments every provider accepts. `deferred`: tools the turn
/// holds back behind `tool_search` (`tools::offer`); they may be called by
/// their name or through `call_tool`.
pub fn prepare(tools: &[Value], deferred: &[Value], calls: &mut [ToolCall], cut_by_limit: bool) -> Vec<Prepared> {
    calls
        .iter_mut()
        .map(|c| {
            if let Some(p) = deferred_call(tools, deferred, c, cut_by_limit) {
                return p;
            }
            let mut p = repair::prepare(tools, &c.name, &c.arguments, cut_by_limit);
            // A patch written as a shell command, where apply_patch is held back.
            let patch = deferred.iter().find(|d| d.pointer("/function/name").and_then(Value::as_str) == Some("apply_patch"));
            if let (Some(def), true) = (patch, p.error.as_deref().is_some_and(|e| e.contains("patches are applied by the tool apply_patch"))) {
                let both: Vec<Value> = tools.iter().cloned().chain(std::iter::once(def.clone())).collect();
                p = repair::prepare(&both, &c.name, &c.arguments, cut_by_limit);
                if p.error.is_none() && p.name == "apply_patch" {
                    c.name = "call_tool".into();
                    c.arguments = json!({ "name": p.name, "arguments": p.args }).to_string();
                    return p;
                }
            }
            let valid = serde_json::from_str::<Value>(&c.arguments).is_ok_and(|v| v.is_object());
            if p.error.is_none() {
                // As it was written, unless something had to be mended.
                if p.name != c.name || !valid {
                    c.name = p.name.clone();
                    c.arguments = p.args.to_string();
                }
            } else {
                c.name = c.name.trim().chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).take(64).collect();
                if c.name.is_empty() {
                    c.name = "unknown".into();
                }
                if !valid {
                    c.arguments = "{}".into();
                }
            }
            p
        })
        .collect()
}

/// A call to a tool the request does not list but the turn holds back: by its
/// name (a model that knows it from before, or guessed it), or through
/// `call_tool`. It runs as the real tool, so approvals, hooks, plan mode and
/// the owner's rules see what it does. The history holds it as a `call_tool`
/// call, which the request does list: some providers refuse calls to tools
/// they were not given.
fn deferred_call(tools: &[Value], deferred: &[Value], c: &mut ToolCall, cut_by_limit: bool) -> Option<Prepared> {
    if deferred.is_empty() {
        return None;
    }
    let wrapped = repair::resolve_name(tools, &c.name) == Some("call_tool");
    let (name, raw) = if wrapped {
        let v = match repair::parse_args(&c.arguments) {
            repair::Parsed::Good(v) | repair::Parsed::Mended(v) => v,
            _ => return None,
        };
        let name = v.get("name").and_then(Value::as_str)?.to_string();
        let args = v.get("arguments").cloned().filter(|a| !a.is_null()).unwrap_or_else(|| json!({}));
        // Arguments sent as a string of JSON.
        let raw = match args {
            Value::String(s) => s,
            a => a.to_string(),
        };
        (name, raw)
    } else {
        if repair::resolve_name(tools, &c.name).is_some() {
            return None;
        }
        (c.name.clone(), c.arguments.clone())
    };
    let real = repair::resolve_name(deferred, &name)?.to_string();
    // The name as written: its other spellings carry meaning (KillShell ends a session).
    let mut p = repair::prepare(deferred, &name, &raw, cut_by_limit);
    if let Some(e) = p.error.as_mut() {
        // It may never have seen the parameters: they come with the error.
        if let Some(params) = deferred.iter().find(|d| d.pointer("/function/name").and_then(Value::as_str) == Some(real.as_str())).and_then(|d| d.pointer("/function/parameters")) {
            e.push_str(&format!("\n\nThe parameters of {real}: {params}"));
        }
    }
    c.name = "call_tool".into();
    c.arguments = json!({ "name": p.name, "arguments": p.args }).to_string();
    Some(p)
}

/// Stop is handled by these tools themselves: they have something to clean up.
fn stops_itself(name: &str) -> bool {
    matches!(name, "exec" | "exec_session" | "coding_agent" | "ask_user" | "present_plan" | "spawn")
}

fn not_run(id: &str, p: &Prepared, output: String) -> Done {
    Done { id: id.to_string(), name: p.name.clone(), args: p.args.clone(), output, is_error: true, ran: false, images: Vec::new(), file_edits: Vec::new(), touched: Vec::new() }
}

impl Worker<'_> {
    /// What the approval mode says about a call.
    fn decide(&self, name: &str, args: &Value) -> Decision {
        let allowed = approval::allowed_in(self.state, self.session_key);
        let mcp_name = if name == "call_tool" { args.get("name").and_then(Value::as_str).unwrap_or("") } else { name };
        let mode = crate::plan_mode::approval_mode(self.state, self.session_key, &self.cfg.tools.coding.approval);
        let gate = approval::Gate {
            mode: &mode,
            scope: self.scope,
            exec: &self.cfg.tools.exec,
            can_ask: self.can_ask,
            allowed: &allowed,
            mcp_reads: self.state.mcp.is_read_only(mcp_name),
        };
        approval::decide(&gate, name, args)
    }

    /// The call would run without a question to the user.
    pub fn runs_unasked(&self, name: &str, args: &Value) -> bool {
        matches!(self.decide(name, args), Decision::Run)
    }
}

/// Everything that decides whether a call may run. `Err` is the result to give
/// the model instead.
async fn admit(w: &Worker<'_>, host: &dyn Host, p: &Prepared, cancel: &watch::Receiver<bool>) -> Result<(), String> {
    if let Some(e) = &p.error {
        return Err(e.clone());
    }
    if let Some(why) = host.refuses(&p.name, &p.args) {
        return Err(why);
    }
    let hooks = &w.cfg.tools.coding.hooks;
    if !hooks.pre_tool.is_empty() {
        crate::coding::hooks::before_tool(hooks, &p.name, &p.args, &w.scope.project_path, w.session_key).await?;
    }
    match w.decide(&p.name, &p.args) {
        Decision::Run => {}
        Decision::Refuse(text) => return Err(text),
        Decision::Ask { why, remember } => approval::ask(w.state, w.chat_id, w.session_key, &p.name, &p.args, &why, &remember, cancel.clone()).await?,
    }
    // Keep the old content of files this call will change, for /rewind.
    if w.cfg.tools.coding.checkpoints && !w.temporary && matches!(p.name.as_str(), "write_file" | "edit_file" | "apply_patch") {
        let files = crate::coding::checkpoint::paths_for(&p.name, &p.args, w.scope);
        let _ = crate::coding::checkpoint::save(w.session_key, w.turn_id, w.prompt, &files);
    }
    Ok(())
}

async fn run_one(w: &Worker<'_>, host: &dyn Host, id: &str, p: &Prepared, cancel: &watch::Receiver<bool>) -> Done {
    host.started(id, &p.name, &p.args).await;
    let cx = ToolCtx {
        state: w.state,
        cfg: w.cfg,
        scope: w.scope,
        session_key: w.session_key,
        chat_id: w.chat_id,
        reader: w.reader,
        cancel: Some(cancel),
        wakes: w.wakes,
        approved: w.can_ask,
    };
    let work = async {
        match host.own(id, &p.name, &p.args).await {
            Some(r) => r,
            None => execute_tool(cx, id, &p.name, &p.args).await,
        }
    };
    let mut stop = cancel.clone();
    let mut r = if stops_itself(&p.name) {
        work.await
    } else {
        tokio::select! {
            r = work => r,
            _ = stopped(&mut stop) => ToolExecutionResult::error(INTERRUPTED_TOOL_RESULT.to_string()),
        }
    };
    let hooks = &w.cfg.tools.coding.hooks;
    if !hooks.post_tool.is_empty() {
        let notes = crate::coding::hooks::after_tool(hooks, &p.name, &p.args, &r.output, !r.is_error, &w.scope.project_path, w.session_key).await;
        if !notes.is_empty() {
            r.output = format!("{}\n\n{notes}", r.output);
        }
    }
    let done = Done { id: id.to_string(), name: p.name.clone(), args: p.args.clone(), output: r.output, is_error: r.is_error, ran: true, images: r.images, file_edits: r.file_edits, touched: r.touched };
    host.finished(&done).await;
    done
}

/// Runs the calls of one reply (`calls` and `prepared` belong together, see
/// [`prepare`]). The results come in the order of the calls.
pub async fn run_round(w: &Worker<'_>, host: &dyn Host, calls: &[ToolCall], prepared: &[Prepared], cancel: &watch::Receiver<bool>) -> Vec<Done> {
    // Agents run side by side as well: that is what they are for.
    let looks = |p: &Prepared| p.error.is_none() && (p.name == "spawn" || crate::tools::reads_only(w.state, &p.name, &p.args));
    let mut out: Vec<Done> = Vec::with_capacity(calls.len());
    // The owner's rules first, for the whole round in one go.
    let asked: Vec<(&str, &Value)> = prepared.iter().map(|p| (p.name.as_str(), &p.args)).collect();
    let vetoes = host.vetoes(&asked).await;
    let mut i = 0;
    while i < calls.len() {
        // A run of calls that only look, or one call of any other kind.
        let mut end = i + 1;
        if looks(&prepared[i]) {
            while end < calls.len() && looks(&prepared[end]) {
                end += 1;
            }
        }
        let mut ready: Vec<usize> = Vec::new();
        let mut settled: Vec<(usize, Done)> = Vec::new();
        for k in i..end {
            let (c, p) = (&calls[k], &prepared[k]);
            if *cancel.borrow() {
                settled.push((k, not_run(&c.id, p, "Not run: the user stopped the work before this call.".into())));
                continue;
            }
            if let Some(why) = vetoes.get(k).cloned().flatten().filter(|_| p.error.is_none()) {
                host.started(&c.id, &p.name, &p.args).await;
                let d = not_run(&c.id, p, why);
                host.finished(&d).await;
                settled.push((k, d));
                continue;
            }
            match admit(w, host, p, cancel).await {
                Ok(()) => ready.push(k),
                Err(text) => {
                    host.started(&c.id, &p.name, &p.args).await;
                    let d = not_run(&c.id, p, text);
                    host.finished(&d).await;
                    settled.push((k, d));
                }
            }
        }
        let ran: Vec<(usize, Done)> = futures_util::stream::iter(ready.into_iter().map(|k| async move { (k, run_one(w, host, &calls[k].id, &prepared[k], cancel).await) }))
            .buffered(AT_ONCE)
            .collect()
            .await;
        settled.extend(ran);
        settled.sort_by_key(|(k, _)| *k);
        out.extend(settled.into_iter().map(|(_, d)| d));
        i = end;
    }
    // Many large results together are more than one round may add.
    if out.len() > 1 {
        let mut texts: Vec<String> = out.iter_mut().map(|d| std::mem::take(&mut d.output)).collect();
        crate::tools::output::balance(&mut texts, w.round_chars);
        for (d, t) in out.iter_mut().zip(texts) {
            d.output = t;
        }
    }
    out
}

/// A result as a message of the conversation.
pub fn result_message(d: &Done) -> Value {
    result_message_as(d, &d.name)
}

/// A result under the name its call has in the history (`call_tool` for a tool
/// that was held back): Gemini matches results to calls by name.
pub fn result_message_as(d: &Done, name: &str) -> Value {
    json!({ "role": "tool", "tool_call_id": d.id, "name": name, "content": d.output })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DbStore;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct Tester {
        log: Mutex<Vec<String>>,
        now: AtomicUsize,
        most: AtomicUsize,
        began: Arc<Mutex<Option<Instant>>>,
    }

    #[async_trait::async_trait]
    impl Host for Tester {
        async fn started(&self, _id: &str, name: &str, _args: &Value) {
            self.log.lock().unwrap().push(format!("+{name}"));
        }
        async fn finished(&self, d: &Done) {
            self.log.lock().unwrap().push(format!("-{}", d.name));
        }
        async fn own(&self, _id: &str, name: &str, args: &Value) -> Option<ToolExecutionResult> {
            // Stands in for the real tools: takes the time it is told to.
            let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(n, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(80))).await;
            self.now.fetch_sub(1, Ordering::SeqCst);
            Some(crate::tools::ok(format!("{name} {}", args["n"])))
        }
        fn refuses(&self, name: &str, _args: &Value) -> Option<String> {
            (name == "write_file").then(|| "not while planning".to_string())
        }
    }

    #[test]
    fn held_back_tools_run_as_themselves_and_are_kept_as_call_tool() {
        let def = |n: &str, props: Value| json!({ "type": "function", "function": { "name": n, "description": n, "parameters": { "type": "object", "properties": props } } });
        let core = vec![def("exec", json!({ "command": { "type": "string" } })), def("call_tool", json!({ "name": { "type": "string" }, "arguments": { "type": "object" } }))];
        let held = vec![
            def("exec_session", json!({ "session_id": { "type": "string" }, "terminate": { "type": "boolean" } })),
            def("apply_patch", json!({ "edits": { "type": "array" }, "patch": { "type": "string" } })),
        ];
        let mut calls = vec![
            call("a", "KillShell", json!({ "shell_id": "s1" })),
            call("b", "call_tool", json!({ "name": "exec_session", "arguments": { "session_id": "s2" } })),
            call("c", "exec", json!({ "command": "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch\nEOF" })),
        ];
        let p = prepare(&core, &held, &mut calls, false);
        assert_eq!((p[0].name.as_str(), p[0].args["terminate"].as_bool()), ("exec_session", Some(true)), "KillShell still ends it");
        assert_eq!((p[1].name.as_str(), p[1].args["session_id"].as_str()), ("exec_session", Some("s2")));
        assert_eq!(p[2].name, "apply_patch", "{:?}", p[2].error);
        // The history only holds calls the request offers.
        assert!(calls.iter().all(|c| c.name == "call_tool"));
        let wrapped: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(wrapped["name"], "exec_session");
        assert_eq!(crate::tools::stored_call(&json!({ "function": { "name": "call_tool", "arguments": calls[2].arguments } })).0, "apply_patch");
    }

    fn call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall { id: id.into(), name: name.into(), arguments: args.to_string(), extra: None }
    }

    fn setup() -> (Arc<AppState>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("puni-round-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("ws")).unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.join("ws").to_string_lossy().to_string();
        (AppState::new(cfg, DbStore::open(&root.join("s.sqlite3")).unwrap()), root)
    }

    async fn run(state: &Arc<AppState>, t: &Tester, mut calls: Vec<ToolCall>, cancel: &watch::Receiver<bool>) -> (Vec<Done>, Vec<ToolCall>) {
        let cfg = state.config.read().await.clone();
        let scope = WorkspaceScope::from_default(&cfg);
        let tools = crate::tools::tool_definitions_for_scope(state, &cfg, Some(&scope)).await;
        // (Temporary: checkpoints would go to the data folder of whoever runs the tests.)
        let w = Worker { state, cfg: &cfg, scope: &scope, session_key: "websocket:t", chat_id: "t", turn_id: "t1", prompt: "", reader: "websocket:t", tools: &tools, can_ask: false, temporary: true, wakes: false, round_chars: 100_000 };
        let prepared = prepare(&tools, &[], &mut calls, false);
        *t.began.lock().unwrap() = Some(Instant::now());
        (run_round(&w, t, &calls, &prepared, cancel).await, calls)
    }

    fn tester() -> Tester {
        Tester { log: Default::default(), now: AtomicUsize::new(0), most: AtomicUsize::new(0), began: Default::default() }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn looking_runs_side_by_side_and_changing_alone() {
        let (state, root) = setup();
        let t = tester();
        let (_keep, cancel) = watch::channel(false);
        let calls = vec![
            call("1", "read_file", json!({"path": "a", "n": 1, "ms": 120})),
            call("2", "grep", json!({"pattern": "x", "n": 2, "ms": 20})),
            call("3", "edit_file", json!({"path": "a", "old_text": "x", "new_text": "y", "n": 3})),
            call("4", "read_file", json!({"path": "b", "n": 4})),
            call("5", "list_dir", json!({"path": ".", "n": 5})),
        ];
        let (done, _) = run(&state, &t, calls, &cancel).await;
        assert!(t.began.lock().unwrap().unwrap().elapsed() < Duration::from_millis(900));
        assert_eq!(done.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["1", "2", "3", "4", "5"], "in the order of the calls");
        assert_eq!(t.most.load(Ordering::SeqCst), 2);
        let log = t.log.lock().unwrap().clone();
        let at = |s: &str| log.iter().position(|l| l == s).unwrap();
        assert!(at("-read_file") < at("+edit_file") && at("-grep") < at("+edit_file"), "the edit waits: {log:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn refused_and_unreadable_calls_get_an_answer() {
        let (state, root) = setup();
        let t = tester();
        let (_keep, cancel) = watch::channel(false);
        let mut bad = call("2", "Bash", json!({}));
        bad.arguments = "{\"command\": \"dir\",}".into();
        let calls = vec![call("1", "write_file", json!({"path": "a", "content": "x"})), bad, call("3", "no such tool!", json!({}))];
        let (done, calls) = run(&state, &t, calls, &cancel).await;
        assert!(done[0].output.contains("not while planning") && !done[0].ran);
        // Another CLI's name and broken JSON: put right, also in the history.
        assert!(done[1].ran && done[1].name == "exec");
        assert_eq!((calls[1].name.as_str(), calls[1].arguments.as_str()), ("exec", "{\"command\":\"dir\"}"));
        assert!(done[2].is_error && !done[2].ran && calls[2].name == "no_such_tool_");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_patch_through_the_shell_meets_the_same_rules() {
        let (state, root) = setup();
        let t = tester();
        let (_keep, cancel) = watch::channel(false);
        let patch = |text: &str| json!({ "command": format!("apply_patch <<'EOF'\n*** Begin Patch\n{text}\n*** End Patch\nEOF") });
        let calls = vec![call("1", "exec", patch("*** Add File: .git/hooks/pre-commit\n+echo hi")), call("2", "exec", patch("*** Add File: a.txt\n+hi"))];
        let (done, calls) = run(&state, &t, calls, &cancel).await;
        assert!(!done[0].ran && done[0].output.contains("changes Git's own files"), "{}", done[0].output);
        assert!(done[1].ran && done[1].name == "apply_patch" && calls[1].name == "apply_patch");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn stop_ends_the_round_at_once() {
        let (state, root) = setup();
        let t = tester();
        let (stop, cancel) = watch::channel(false);
        let calls = vec![call("1", "web_fetch", json!({"url": "https://x.example", "ms": 5_000})), call("2", "edit_file", json!({"path": "a", "old_text": "x", "new_text": "y"}))];
        let began = t.began.clone();
        tokio::spawn(async move {
            while began.lock().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = stop.send(true);
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let (done, _) = run(&state, &t, calls, &cancel).await;
        assert!(t.began.lock().unwrap().unwrap().elapsed() < Duration::from_secs(2));
        assert_eq!(done[0].output, INTERRUPTED_TOOL_RESULT);
        assert!(!done[1].ran && done[1].output.starts_with("Not run"));
        let _ = std::fs::remove_dir_all(root);
    }
}
