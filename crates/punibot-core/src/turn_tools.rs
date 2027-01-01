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
use crate::tools::{ToolCtx, ToolExecutionResult};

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
    /// The owner's rules, for what they want to be asked about first.
    pub guard: Option<&'a crate::rules::Guard>,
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
    /// What the net below the owner's rules stopped or undid while it ran.
    pub told: crate::rules::net::Told,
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
    /// The owner's rules, when they are others than at the beginning of the
    /// round: an earlier call may have taken its time.
    async fn rules(&self) -> Option<Arc<Option<crate::rules::Guard>>> {
        None
    }
    /// What the owner's rules say about calls that are about to run
    /// (`crate::rules`): for each, why it may not. Empty: nothing to say.
    async fn vetoes(&self, _calls: &[(&str, &Value)]) -> Vec<Option<String>> {
        Vec::new()
    }
    /// What the owner has to be asked before this call although nothing
    /// forbids it: something a rule wants cannot be done here.
    async fn asks(&self, _name: &str, _args: &Value) -> Option<crate::rules::proof::Question> {
        None
    }
    /// The user has let a question of this turn run out: whoever was there has
    /// left, and nothing waits for an answer again.
    fn is_away(&self) -> bool {
        false
    }
    fn went_away(&self) {}
    /// The result without what the owner's rules keep closed; `None`: as it is.
    fn screen(&self, _name: &str, _output: &str) -> Option<String> {
        None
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
            let p = repair::prepare(tools, &c.name, &c.arguments, cut_by_limit);
            let listed = |n: &str| tools.iter().any(|t| t.pointer("/function/name").and_then(Value::as_str) == Some(n));
            let valid = serde_json::from_str::<Value>(&c.arguments).is_ok_and(|v| v.is_object());
            if p.error.is_none() && !listed(&p.name) && listed("call_tool") {
                // A tool that is not offered any more (`rg`).
                c.name = "call_tool".into();
                c.arguments = json!({ "name": p.name, "arguments": p.args }).to_string();
            } else if p.error.is_none() {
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

/// The tool and the arguments inside a `call_tool` call. The arguments may be
/// a string of JSON, or stand beside the name without an object around them.
fn wrapped_call(raw: &str) -> Option<(String, String)> {
    let (repair::Parsed::Good(Value::Object(mut v)) | repair::Parsed::Mended(Value::Object(mut v))) = repair::parse_args(raw) else { return None };
    let name = ["name", "tool", "tool_name"].iter().find_map(|k| v.get(*k).and_then(Value::as_str).map(|n| (*k, n.to_string())));
    let (key, name) = name?;
    v.remove(key);
    for k in ["arguments", "args", "parameters", "params", "input"] {
        match v.get(k) {
            Some(a @ Value::Object(_)) => return Some((name, a.to_string())),
            Some(Value::String(s)) if s.trim_start().starts_with('{') => return Some((name, s.clone())),
            _ => {}
        }
    }
    if v.get("arguments").is_some_and(Value::is_null) {
        v.remove("arguments");
    }
    Some((name, Value::Object(v).to_string()))
}

/// A call to a tool the request does not list but the turn holds back: by its
/// name (a model that knows it from before, or guessed it), or through
/// `call_tool`. It runs as the real tool, so approvals, hooks, plan mode and
/// the owner's rules see what it does. The history holds it as a `call_tool`
/// call, which the request does list: some providers refuse calls to tools
/// they were not given. A listed tool called through `call_tool` (it was held
/// back in an earlier turn) becomes a plain call of that tool.
fn deferred_call(tools: &[Value], deferred: &[Value], c: &mut ToolCall, cut_by_limit: bool) -> Option<Prepared> {
    let wrapped = repair::resolve_name(tools, &c.name) == Some("call_tool");
    let (name, raw) = if wrapped {
        let (name, raw) = wrapped_call(&c.arguments)?;
        let held = deferred.iter().any(|d| d.pointer("/function/name").and_then(Value::as_str) == Some(name.as_str()));
        if !held && repair::resolve_name(tools, &name).is_some_and(|n| n != "call_tool") {
            let p = repair::prepare(tools, &name, &raw, cut_by_limit);
            (c.name, c.arguments) = (p.name.clone(), p.args.to_string());
            return Some(p);
        }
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

/// Stop is handled by these tools themselves: they have something to clean up, or
/// something is there already (pictures that were painted) and has to be told.
fn stops_itself(name: &str) -> bool {
    matches!(name, "exec" | "exec_session" | "coding_agent" | "ask_user" | "present_plan" | "spawn" | "generate_image")
}

fn not_run(id: &str, p: &Prepared, output: String) -> Done {
    Done { id: id.to_string(), name: p.name.clone(), args: p.args.clone(), output, is_error: true, ran: false, images: Vec::new(), file_edits: Vec::new(), touched: Vec::new(), told: Default::default() }
}

impl Worker<'_> {
    /// What the approval mode says about a call.
    fn decide(&self, name: &str, args: &Value) -> Decision {
        let allowed = approval::allowed_in(self.state, self.session_key);
        let mcp_name = if name == "call_tool" { args.get("name").and_then(Value::as_str).unwrap_or("") } else { name };
        // A rule of the owner that wants to be asked first counts in every mode.
        if let Some(v) = self.guard.filter(|g| g.broken.is_none()).and_then(|g| crate::rules::ask_first(&g.rules_for(name, args), name, args, self.scope)) {
            return if self.can_ask { Decision::Ask { why: crate::rules::asks_because(&v), remember: Vec::new() } } else { Decision::Refuse(crate::rules::nobody_to_ask(&v)) };
        }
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

/// Everything that decides whether a call may run: `Ok` with whether somebody
/// was asked, which takes its time. `Err` is the result to give the model
/// instead.
async fn admit(w: &Worker<'_>, host: &dyn Host, p: &Prepared, cancel: &watch::Receiver<bool>) -> Result<bool, String> {
    if let Some(e) = &p.error {
        return Err(e.clone());
    }
    if let Some(why) = host.refuses(&p.name, &p.args) {
        return Err(why);
    }
    let hooks = &w.cfg.tools.coding.hooks;
    if !hooks.pre_tool.is_empty() {
        crate::coding::hooks::before_tool(hooks, &p.name, &p.args, &w.scope.project_path, w.session_key).await.map_err(|e| host.screen("hook", &e).unwrap_or(e))?;
    }
    let more = host.asks(&p.name, &p.args).await;
    // One question for the call, whoever wants to ask.
    let question = match (w.decide(&p.name, &p.args), more) {
        (Decision::Refuse(text), _) => return Err(text),
        (Decision::Run, None) => None,
        (Decision::Run, Some(q)) => Some((q.why, q.remember)),
        (Decision::Ask { why, remember }, None) => Some((why, remember)),
        (Decision::Ask { why, .. }, Some(q)) => Some((format!("{}. {why}", q.why).trim_end_matches([' ', '.']).to_string(), Vec::new())),
    };
    if let Some((why, remember)) = &question {
        // (Not run instead: he chose to be asked.)
        if host.is_away() {
            return Err("Error: not run: this needs the user's permission, and they did not answer the last question. Do not try to reach the same result another way. Go on with what needs no permission, and say at the end what is waiting for the user.".into());
        }
        if let Err(text) = approval::ask(w.state, w.chat_id, w.session_key, &p.name, &p.args, why, remember, cancel.clone()).await {
            if text.starts_with(approval::NOBODY_ANSWERED) {
                host.went_away();
            }
            return Err(text);
        }
    }
    // Keep the old content of files this call will change, for /rewind.
    if w.cfg.tools.coding.checkpoints && !w.temporary && matches!(p.name.as_str(), "write_file" | "edit_file" | "apply_patch") {
        let files = crate::coding::checkpoint::paths_for(&p.name, &p.args, w.scope);
        let (chat, turn, prompt) = (w.session_key.to_string(), w.turn_id.to_string(), w.prompt.to_string());
        // (It waits a moment for a file somebody holds.)
        let saved = tokio::task::spawn_blocking(move || crate::coding::checkpoint::save(&chat, &turn, &prompt, &files)).await;
        if let Some(why) = without_a_copy(w.reader, p, &saved.ok().and_then(Result::ok).unwrap_or_default()) {
            return Err(why);
        }
    }
    Ok(question.is_some())
}

/// Why a file that is there but could not be copied is not changed: whoever
/// holds it may let go right now, and then what it held would be gone for good.
/// (A patch goes on: it finds the file shut itself, and changes the others.)
fn without_a_copy(reader: &str, p: &Prepared, missed: &[(PathBuf, std::io::Error)]) -> Option<String> {
    let (path, e) = missed.first().filter(|_| p.name != "apply_patch")?;
    let mut said = format!("Error: {} was not changed: what it holds now cannot be read: {}", crate::workspaces::clean_win_path(path), crate::tools::text_file::explain(e));
    // Nobody has to write the text again.
    if let Some(text) = p.args.get("content").and_then(Value::as_str).filter(|_| p.name == "write_file") {
        crate::tools::file_state::keep_refused(reader, path, text.to_string(), 0);
        said.push_str(&format!(". Your text is kept: to try again, call write_file with {} and no content.", json!({ "path": p.args["path"], "confirm": true })));
    }
    Some(said)
}

/// Runs one call. The second: the session of its command when that was waited
/// for and still runs.
async fn run_one(w: &Worker<'_>, host: &dyn Host, id: &str, p: &Prepared, cancel: &watch::Receiver<bool>) -> (Done, Option<String>) {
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
        closed: w.guard.and_then(|g| g.closed.as_ref()),
        net: None,
    };
    let work = async {
        match host.own(id, &p.name, &p.args).await {
            Some(r) => r,
            None => crate::rules::net::run(cx, w.guard, id, &p.name, &p.args).await,
        }
    };
    let mut stop = cancel.clone();
    let mut r = if stops_itself(&p.name) {
        work.await
    } else {
        tokio::select! {
            r = work => r,
            _ = stopped(&mut stop) => {
                if p.name == "read_file" {
                    crate::tools::read_not_delivered(w.scope, w.reader, &p.args);
                }
                ToolExecutionResult::error(INTERRUPTED_TOOL_RESULT.to_string())
            }
        }
    };
    if let Some(text) = host.screen(&p.name, &r.output) {
        r.output = text;
    }
    let hooks = &w.cfg.tools.coding.hooks;
    if !hooks.post_tool.is_empty() {
        let notes = crate::coding::hooks::after_tool(hooks, &p.name, &p.args, &r.output, !r.is_error, &w.scope.project_path, w.session_key).await;
        let notes = host.screen("hook", &notes).unwrap_or(notes);
        if !notes.is_empty() {
            r.output = format!("{}\n\n{notes}", r.output);
        }
    }
    let done = Done { id: id.to_string(), name: p.name.clone(), args: p.args.clone(), output: r.output, is_error: r.is_error, ran: true, images: r.images, file_edits: r.file_edits, touched: r.touched, told: r.told };
    host.finished(&done).await;
    (done, r.goes_on)
}

/// The user has written, and the turn has not read it yet.
fn has_written(w: &Worker<'_>) -> bool {
    w.wakes && crate::tools::shell::user_waits(w.state, w.chat_id)
}

/// Whether a call may run while a command in front of it, which was waited for,
/// still does: it only looks, waits itself, or has nothing to do with what
/// commands do. Anything else may need what that command has not done yet
/// (`npm run build` behind `npm ci`, a commit behind the tests, a file in a
/// folder that is still being made).
fn runs_beside(w: &Worker<'_>, p: &Prepared) -> bool {
    let text = |k: &str| p.args.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("");
    match p.name.as_str() {
        "todo_write" | "memory" => true,
        // (What is said or asked now may have changed with what he has written.)
        "ask_user" => !has_written(w),
        // (A file may be the one the command makes.)
        "message" => !has_written(w) && p.args.get("media").is_none_or(|m| m.is_null() || m.as_array().is_some_and(Vec::is_empty)),
        // An agent that changes nothing.
        "spawn" => !has_written(w) && text("resume").is_empty() && crate::agent_defs::find(&crate::agent_defs::all(std::path::Path::new(&w.scope.project_path), &crate::config::data_dir()), text("agent")).is_some_and(|a| a.read_only),
        "exec_session" if crate::plan_mode::only_waits(&p.args) => true,
        name => crate::tools::reads_only(w.state, name, &p.args),
    }
}

/// Keeps the text of a whole file that has to wait, so that nobody has to write
/// it again, and returns the call that takes it. Not where somebody has to see
/// the text before it is written: a hook, the user, the owner's rules, or the
/// question whether a line in it stands for text left out.
async fn kept_text(w: &Worker<'_>, host: &dyn Host, p: &Prepared) -> Option<Value> {
    let text = p.args.get("content").and_then(Value::as_str).filter(|_| p.name == "write_file")?;
    let path = crate::workspaces::resolve_file(p.args.get("path")?.as_str()?, w.scope).ok()?;
    let looked_at = !w.cfg.tools.coding.hooks.pre_tool.is_empty() || host.refuses(&p.name, &p.args).is_some() || !w.runs_unasked(&p.name, &p.args) || crate::tools::edit_match::omission(text, "", "").is_some();
    if looked_at || host.vetoes(&[(p.name.as_str(), &p.args)]).await.iter().any(Option::is_some) {
        return None;
    }
    crate::tools::file_state::keep_refused(w.reader, &path, text.to_string(), 0);
    Some(json!({ "path": p.args["path"], "confirm": true }))
}

/// How the result of a call begins that was not started for that reason.
const HAS_TO_WAIT: &str = "Not run: the command before this call still runs";

/// `kept`: the call that takes the text of this one ([`kept_text`]).
fn has_to_wait(w: &Worker<'_>, session: &str, kept: Option<Value>) -> String {
    let again = match kept {
        Some(call) => format!("Your text is kept: when that command has ended, call write_file with {call} and no content."),
        None => "Send it again when that command has ended, or, if that is a server, once it is up.".to_string(),
    };
    if has_written(w) {
        format!("{HAS_TO_WAIT} (session {session}), and the user has written. Read the message first. If this call is still wanted after that: {again}")
    } else {
        format!("{HAS_TO_WAIT} (session {session}), and this one may need what it does. {again}")
    }
}

/// A call that was not started because a command in front of it still runs:
/// nothing has failed.
pub fn waits(d: &Done) -> bool {
    !d.ran && d.output.starts_with(HAS_TO_WAIT)
}

/// Runs the calls of one reply (`calls` and `prepared` belong together, see
/// [`prepare`]). The results come in the order of the calls. The owner's rules
/// judge each call right before it runs: what an earlier one of the same reply
/// wrote (`push.sh`, a script in package.json) or switched (`git switch main`)
/// decides what it means.
pub async fn run_round(w: &Worker<'_>, host: &dyn Host, calls: &[ToolCall], prepared: &[Prepared], cancel: &watch::Receiver<bool>) -> Vec<Done> {
    // A command of this reply that was waited for and still runs.
    let mut unfinished: Option<String> = None;
    let mut out: Vec<Done> = Vec::with_capacity(calls.len());
    let mut i = 0;
    while i < calls.len() {
        if let Some(session) = unfinished.as_ref().filter(|_| !*cancel.borrow() && prepared[i].error.is_none() && !runs_beside(w, &prepared[i])) {
            let kept = kept_text(w, host, &prepared[i]).await;
            out.push(not_run(&calls[i].id, &prepared[i], has_to_wait(w, session, kept)));
            i += 1;
            continue;
        }
        // Agents run side by side as well: that is what they are for.
        let looks = |p: &Prepared| p.error.is_none() && (p.name == "spawn" && (unfinished.is_none() || runs_beside(w, p)) || crate::tools::reads_only(w.state, &p.name, &p.args));
        // A run of calls that only look, or one call of any other kind.
        let mut end = i + 1;
        if looks(&prepared[i]) {
            while end < calls.len() && looks(&prepared[end]) {
                end += 1;
            }
        }
        // (Judged, asked about and held: all by the same rules.)
        let now = host.rules().await;
        let w = &Worker { guard: now.as_ref().map_or(w.guard, |g| (**g).as_ref()), ..*w };
        let mut ready: Vec<usize> = Vec::new();
        let mut settled: Vec<(usize, Done)> = Vec::new();
        let asked: Vec<(&str, &Value)> = prepared[i..end].iter().map(|p| (p.name.as_str(), &p.args)).collect();
        // (After Stop nothing runs any more, and nothing has to be judged.)
        let vetoes = if *cancel.borrow() { Vec::new() } else { host.vetoes(&asked).await };
        for k in i..end {
            let (c, p) = (&calls[k], &prepared[k]);
            if *cancel.borrow() {
                settled.push((k, not_run(&c.id, p, "Not run: the user stopped the work before this call.".into())));
                continue;
            }
            let judged = match vetoes.get(k - i).cloned().flatten().filter(|_| p.error.is_none()) {
                Some(why) => Err(why),
                None => match admit(w, host, p, cancel).await {
                    // While the question stood, the files may have changed, and the rules.
                    Ok(true) => {
                        host.rules().await;
                        host.vetoes(&[(p.name.as_str(), &p.args)]).await.into_iter().next().flatten().map_or(Ok(()), Err)
                    }
                    Ok(false) => Ok(()),
                    Err(text) => Err(text),
                },
            };
            match judged {
                Ok(()) => ready.push(k),
                Err(text) => {
                    host.started(&c.id, &p.name, &p.args).await;
                    let d = not_run(&c.id, p, text);
                    host.finished(&d).await;
                    settled.push((k, d));
                }
            }
        }
        let now = host.rules().await;
        let w = &Worker { guard: now.as_ref().map_or(w.guard, |g| (**g).as_ref()), ..*w };
        let ran: Vec<(usize, (Done, Option<String>))> = futures_util::stream::iter(ready.into_iter().map(|k| async move { (k, run_one(w, host, &calls[k].id, &prepared[k], cancel).await) }))
            .buffered(AT_ONCE)
            .collect()
            .await;
        for (k, (done, goes_on)) in ran {
            unfinished = goes_on.or(unfinished);
            settled.push((k, done));
        }
        settled.sort_by_key(|(k, _)| *k);
        out.extend(settled.into_iter().map(|(_, d)| d));
        i = end;
    }
    // Many large results together are more than one round may add.
    if out.len() > 1 {
        let mut texts: Vec<String> = out.iter_mut().map(|d| std::mem::take(&mut d.output)).collect();
        let sizes: Vec<usize> = texts.iter().map(String::len).collect();
        crate::tools::output::balance(&mut texts, w.round_chars);
        for ((d, t), size) in out.iter().zip(&texts).zip(sizes) {
            // What was cut of a file has not been read.
            if d.name == "read_file" && t.len() != size {
                crate::tools::read_not_delivered(w.scope, w.reader, &d.args);
            }
        }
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct Tester {
        log: Mutex<Vec<String>>,
        now: AtomicUsize,
        most: AtomicUsize,
        began: Arc<Mutex<Option<Instant>>>,
        away: AtomicBool,
        /// Files may be written.
        writes: bool,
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
            Some(ToolExecutionResult { goes_on: args["still_runs_in"].as_str().map(str::to_string), ..crate::tools::ok(format!("{name} {}", args["n"])) })
        }
        fn is_away(&self) -> bool {
            self.away.load(Ordering::SeqCst)
        }
        fn went_away(&self) {
            self.away.store(true, Ordering::SeqCst);
        }
        fn refuses(&self, name: &str, _args: &Value) -> Option<String> {
            (name == "write_file" && !self.writes).then(|| "not while planning".to_string())
        }
    }

    #[test]
    fn held_back_tools_run_as_themselves_and_are_kept_as_call_tool() {
        let def = |n: &str, props: Value| json!({ "type": "function", "function": { "name": n, "description": n, "parameters": { "type": "object", "properties": props } } });
        let core = vec![def("exec", json!({ "command": { "type": "string" } })), def("call_tool", json!({ "name": { "type": "string" }, "arguments": { "type": "object" } }))];
        let held = vec![
            def("exec_session", json!({ "session_id": { "type": "string" }, "terminate": { "type": "boolean" } })),
            def("cron", json!({ "action": { "type": "string" } })),
        ];
        let mut calls = vec![
            call("a", "KillShell", json!({ "shell_id": "s1" })),
            call("b", "call_tool", json!({ "name": "exec_session", "arguments": { "session_id": "s2" } })),
            // Its arguments beside the name, or as text.
            call("c", "call_tool", json!({ "name": "cron", "action": "list" })),
            call("d", "call_tool", json!({ "tool": "cron", "arguments": "{\"action\":\"list\"}" })),
        ];
        let p = prepare(&core, &held, &mut calls, false);
        assert_eq!((p[0].name.as_str(), p[0].args["terminate"].as_bool()), ("exec_session", Some(true)), "KillShell still ends it");
        assert_eq!((p[1].name.as_str(), p[1].args["session_id"].as_str()), ("exec_session", Some("s2")));
        for p in &p[2..] {
            assert_eq!((p.name.as_str(), &p.args), ("cron", &json!({ "action": "list" })));
        }
        // The history only holds calls the request offers.
        assert!(calls.iter().all(|c| c.name == "call_tool"));
        let wrapped: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(wrapped["name"], "exec_session");
        assert_eq!(crate::tools::stored_call(&json!({ "function": { "name": "call_tool", "arguments": calls[2].arguments } })).0, "cron");
    }

    #[test]
    fn a_listed_tool_called_through_call_tool_is_called_directly() {
        let def = |n: &str, props: Value| json!({ "type": "function", "function": { "name": n, "description": n, "parameters": { "type": "object", "properties": props } } });
        let core = vec![
            def("read_file", json!({ "path": { "type": "string" } })),
            def("grep", json!({ "pattern": { "type": "string" } })),
            def("apply_patch", json!({ "edits": { "type": "array" }, "patch": { "type": "string" } })),
            def("call_tool", json!({ "name": { "type": "string" }, "arguments": { "type": "object" } })),
        ];
        for held in [vec![], vec![def("cron", json!({ "action": { "type": "string" } }))]] {
            let mut calls = vec![
                call("a", "call_tool", json!({ "name": "read_file", "arguments": { "path": "a" } })),
                call("b", "call_tool", json!({ "name": "apply_patch", "arguments": { "patch": "*** Begin Patch\n*** Delete File: a\n*** End Patch" } })),
                call("c", "call_tool", json!({ "name": "Read", "file_path": "b" })),
                // Not offered any more, and more than grep can do: it runs, and the history keeps to what is offered.
                call("d", "rg", json!({ "args": ["--pcre2", "x"] })),
            ];
            let p = prepare(&core, &held, &mut calls, false);
            assert!(p.iter().all(|p| p.error.is_none()), "{p:?}");
            assert_eq!(p.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["read_file", "apply_patch", "read_file", "rg"]);
            assert_eq!(calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["read_file", "apply_patch", "read_file", "call_tool"]);
            assert_eq!(calls[2].arguments, r#"{"path":"b"}"#);
        }
        // An MCP tool nobody lists stays a call_tool call.
        let mut calls = vec![call("a", "call_tool", json!({ "name": "mcp_x_y", "arguments": {} }))];
        assert_eq!(prepare(&core, &[], &mut calls, false)[0].name, "call_tool");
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

    async fn run(state: &Arc<AppState>, t: &Tester, calls: Vec<ToolCall>, cancel: &watch::Receiver<bool>) -> (Vec<Done>, Vec<ToolCall>) {
        run_for(state, t, calls, cancel, false).await
    }

    async fn run_for(state: &Arc<AppState>, t: &Tester, mut calls: Vec<ToolCall>, cancel: &watch::Receiver<bool>, can_ask: bool) -> (Vec<Done>, Vec<ToolCall>) {
        let cfg = state.config.read().await.clone();
        let scope = WorkspaceScope::from_default(&cfg);
        let tools = crate::tools::tool_definitions_for_scope(state, &cfg, Some(&scope)).await;
        // (Temporary: checkpoints would go to the data folder of whoever runs the tests.)
        let w = Worker { state, cfg: &cfg, scope: &scope, session_key: "websocket:t", chat_id: "t", turn_id: "t1", prompt: "", reader: "websocket:t", tools: &tools, guard: None, can_ask, temporary: true, wakes: false, round_chars: 100_000 };
        let prepared = prepare(&tools, &[], &mut calls, false);
        *t.began.lock().unwrap() = Some(Instant::now());
        (run_round(&w, t, &calls, &prepared, cancel).await, calls)
    }

    fn tester() -> Tester {
        Tester { log: Default::default(), now: AtomicUsize::new(0), most: AtomicUsize::new(0), began: Default::default(), away: AtomicBool::new(false), writes: false }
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

    /// `npm run build` behind an `npm ci` that takes longer than anybody waits:
    /// it is not started beside it. What only looks still runs.
    #[tokio::test]
    async fn what_may_need_a_command_waits_for_its_end() {
        let (state, root) = setup();
        let t = tester();
        let (_keep, cancel) = watch::channel(false);
        let edit = |id: &str| call(id, "edit_file", json!({"path": "a", "old_text": "x", "new_text": "y", "ms": 1}));
        let calls = vec![
            edit("1"),
            call("2", "exec", json!({"command": "npm ci", "still_runs_in": "exec-1", "ms": 1})),
            call("3", "exec", json!({"command": "npm run build", "ms": 1})),
            call("4", "read_file", json!({"path": "a", "ms": 1})),
            call("5", "spawn", json!({"task": "Tidy up the whole folder.", "ms": 1})),
            call("6", "exec_session", json!({"session_id": "exec-9", "until_exit": true, "ms": 1})),
            edit("7"),
            // These have nothing to do with it, unless they send what it makes.
            call("8", "todo_write", json!({"todos": [{"content": "Install", "status": "in_progress"}], "ms": 1})),
            call("9", "message", json!({"content": "Đang cài.", "ms": 1})),
            call("10", "message", json!({"content": "Đây.", "media": ["dist/a.zip"], "ms": 1})),
            call("11", "spawn", json!({"task": "Find out where the port is set.", "agent": "explore", "ms": 1})),
        ];
        let (done, _) = run(&state, &t, calls, &cancel).await;
        assert_eq!(done.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11"], "every call has its result");
        assert_eq!(done.iter().map(|d| d.ran).collect::<Vec<_>>(), [true, true, false, true, false, true, false, true, true, false, true]);
        for d in done.iter().filter(|d| !d.ran) {
            assert!(waits(d) && d.is_error && d.output.contains("exec-1"), "{}", d.output);
        }
        assert!(!waits(&done[1]));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A whole file is long: held back, it need not be written again.
    #[tokio::test]
    async fn a_file_that_has_to_wait_is_not_written_twice() {
        let (state, root) = setup();
        let t = Tester { writes: true, ..tester() };
        let (_keep, cancel) = watch::channel(false);
        let write = |id: &str, path: &str, content: &str| call(id, "write_file", json!({"path": path, "content": content}));
        let calls = vec![call("1", "exec", json!({"command": "npm create vite@latest", "still_runs_in": "exec-1", "ms": 1})), write("2", "a.js", "let a;"), write("3", "b.js", "// ... rest of the code"), call("4", "exec", json!({"command": "npm run build"}))];
        let (done, _) = run(&state, &t, calls, &cancel).await;
        assert!(done[1..].iter().all(waits), "{}", done[1].output);
        assert!(done[1].output.contains(r#"call write_file with {"confirm":true,"path":"a.js"} and no content"#), "{}", done[1].output);
        // (Whether that line is meant is asked when the call comes again.)
        assert!(done[2].output.contains("Send it again") && done[3].output.contains("Send it again"));
        let scope = WorkspaceScope::from_default(&*state.config.read().await);
        let kept = |path: &str| crate::tools::file_state::take_refused("websocket:t", &crate::workspaces::resolve_file(path, &scope).unwrap());
        assert_eq!((kept("a.js"), kept("b.js")), (Some(("let a;".to_string(), 0)), None));
        // The user wants to see every change before it is made.
        state.config.write().await.tools.coding.approval = "ask".into();
        let calls = vec![call("1", "read_file", json!({"path": "a", "still_runs_in": "exec-1", "ms": 1})), write("2", "a.js", "let a;")];
        let (done, _) = run_for(&state, &t, calls, &cancel, true).await;
        assert!(waits(&done[1]) && done[1].output.contains("Send it again") && kept("a.js").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Who does not answer one question is not waited for at the next one, and
    /// what he wanted to be asked about does not run without him either.
    #[tokio::test(start_paused = true)]
    async fn nobody_waits_twice_for_a_user_who_has_left() {
        let (state, root) = setup();
        state.config.write().await.tools.coding.approval = "ask".into();
        let t = tester();
        let (_keep, cancel) = watch::channel(false);
        let edit = |id: &str| call(id, "edit_file", json!({"path": "a", "old_text": "x", "new_text": "y"}));
        let from = tokio::time::Instant::now();
        let (done, _) = run_for(&state, &t, vec![edit("1"), edit("2"), call("3", "read_file", json!({"path": "a"}))], &cancel, true).await;
        assert!(from.elapsed() < Duration::from_secs(700), "one wait of ten minutes: {:?}", from.elapsed());
        assert!(!done[0].ran && done[0].output.starts_with(approval::NOBODY_ANSWERED), "{}", done[0].output);
        assert!(!done[1].ran && done[1].output.contains("needs the user's permission"), "{}", done[1].output);
        assert!(done[2].ran && approval::pending("t").is_empty());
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

    #[test]
    fn a_file_that_cannot_be_copied_is_not_changed() {
        let missed = [(PathBuf::from("C:/ws/so.txt"), std::io::Error::from_raw_os_error(33))];
        let reader = uuid::Uuid::new_v4().to_string();
        let p = |name: &str, args: Value| Prepared { name: name.into(), args, error: None };
        let write = p("write_file", json!({ "path": "so.txt", "content": "mới" }));
        let why = without_a_copy(&reader, &write, &missed).unwrap();
        assert!(why.starts_with("Error: ") && why.contains("so.txt was not changed") && why.contains("Your text is kept"), "{why}");
        assert_eq!(crate::tools::file_state::take_refused(&reader, &missed[0].0), Some(("mới".to_string(), 0)));
        assert!(without_a_copy(&reader, &p("edit_file", json!({ "path": "so.txt" })), &missed).is_some());
        assert!(without_a_copy(&reader, &p("apply_patch", json!({})), &missed).is_none() && without_a_copy(&reader, &write, &[]).is_none());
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
