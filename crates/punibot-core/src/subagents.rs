//! Subagents: helpers with a conversation of their own. They do a part of the
//! work (a search through many files, a review, a side job) without filling
//! the main conversation, and hand back one report.
//!
//! A subagent runs on the same loop as the main agent (`agent::run_sub`), with
//! another prompt, fewer tools and no way to start helpers itself. It belongs
//! to the chat that asked for it: that chat's approvals, checkpoints and
//! folder count for it. The `spawn` tool waits for the report; when the user
//! writes in between, or the model asked for it, the helper goes on in the
//! background and its report arrives as a message. A finished helper can be
//! asked more (`resume`): its conversation is kept for a while.

use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::{watch, Notify, RwLock};

use crate::agent::{InputOrigin, TurnInput};
use crate::agent_defs::{self, AgentDef};
use crate::state::{AppState, TemporaryChat, WorkspaceScope};

/// Finished helpers that can still be asked more.
const KEEP_FINISHED: usize = 24;
/// Longest wait of one `spawn` call; after that the helper goes on in the background.
const LONGEST_WAIT: Duration = Duration::from_secs(1800);

/// What a helper is and whom it works for.
#[derive(Debug, Clone)]
pub struct Brief {
    pub task_id: String,
    pub agent: AgentDef,
    /// The chat that asked: its approvals, checkpoints and settings count.
    pub session_key: String,
    pub chat_id: String,
    pub turn_id: String,
    /// The user is there to answer a question about a risky step.
    pub can_ask: bool,
    /// Plan mode of the chat binds this helper (not one of scheduled work).
    pub plans: bool,
    /// Preset to run on; the chat's own when empty.
    pub model: String,
    /// What the owner said last in the chat that asked: the task is a model's
    /// words, and never counts as the owner's.
    pub owner: String,
    /// What is talked about there, for the rules that hold under a topic.
    pub matter: String,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub brief: Brief,
    pub label: String,
    pub task_description: String,
    /// "queued" | "running" | "stopping" | "done" | "error" | "cancelled"
    pub state: String,
    /// What it is doing: "thinking", "tool:grep".
    pub phase: String,
    pub revision: u64,
    pub iteration: u32,
    pub created_at: f64,
    pub completed_at: Option<f64>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub tool_events: Vec<Value>,
    pub usage: Option<Value>,
    pub thread_events: Vec<Value>,
    /// Files it changed, until the main agent's checks have taken them over, and
    /// when the work on each began: a file that says it is older tells nothing.
    pub edited: Vec<(PathBuf, SystemTime)>,
    /// It has changed files the main agent does not know of yet, other than texts
    /// for people ([`SubagentManager::changed_files`]).
    untold: bool,
    /// A `spawn` call is waiting for the report.
    waited_for: bool,
    cancel: watch::Sender<bool>,
}

fn now_s() -> f64 {
    Utc::now().timestamp_millis() as f64 / 1000.0
}

impl Task {
    pub fn live(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "running" | "stopping")
    }

    fn began_ms(&self) -> i64 {
        (self.created_at * 1000.0).round() as i64
    }

    pub fn elapsed_seconds(&self) -> f64 {
        (self.completed_at.unwrap_or_else(now_s) - self.created_at).max(0.0)
    }

    pub fn to_snapshot(&self) -> Value {
        json!({
            "task_id": self.brief.task_id,
            "agent": self.brief.agent.name,
            "revision": self.revision,
            "label": self.label,
            "task_description": self.task_description,
            "phase": self.phase,
            "state": self.state,
            "elapsed_seconds": self.elapsed_seconds(),
            "iteration": self.iteration,
            "created_at": self.created_at,
            "completed_at": self.completed_at,
            "origin_turn_id": self.brief.turn_id,
            "result": self.result,
            "error": self.error,
            "tool_events": self.tool_events,
            "usage": self.usage,
        })
    }

    /// The report as the result of the `spawn` call, or as a message. One that
    /// broke off says what it had done: nobody should start from the beginning,
    /// or miss a file that was changed.
    fn report(&self) -> String {
        let head = format!("[{} agent \"{}\", {} steps, {:.0} s, id {}]", self.brief.agent.name, self.label, self.iteration, self.elapsed_seconds(), self.brief.task_id);
        match (&self.result, &self.error) {
            (Some(r), _) => format!("{head}\n\n{r}\n\n(To ask this agent more, call spawn with resume \"{}\".)", self.brief.task_id),
            (None, Some(e)) => format!("{head}\n\nIt failed: {e}{}", self.left_behind()),
            (None, None) => format!("{head}\n\nIt was stopped before it had a result.{}", self.left_behind()),
        }
    }

    /// It has changed this file.
    fn changed(&mut self, p: PathBuf) {
        // (A README takes nothing away from a test run that was begun before.)
        self.untold |= !crate::coding::claims::for_people(&p);
        let since = SystemTime::UNIX_EPOCH + Duration::from_secs_f64(self.created_at.max(0.0));
        match self.edited.iter_mut().find(|(e, _)| *e == p) {
            Some(e) => e.1 = since,
            None => self.edited.push((p, since)),
        }
    }

    fn left_behind(&self) -> String {
        let files: Vec<String> = self.edited.iter().take(30).map(|(p, _)| crate::workspaces::clean_win_path(p)).collect();
        let changed = if files.is_empty() { String::new() } else { format!("\nFiles it had changed by then: {}", files.join(", ")) };
        let more = if self.iteration > 1 { format!("\nIts conversation is kept: spawn with resume \"{}\" and the task \"go on\" lets it continue where it was.", self.brief.task_id) } else { String::new() };
        format!("{changed}{more}")
    }
}

/// A `spawn` call.
pub struct Spawn<'a> {
    pub session_key: &'a str,
    pub chat_id: &'a str,
    pub turn_id: &'a str,
    pub scope: &'a WorkspaceScope,
    pub can_ask: bool,
    /// Plan mode is on: only helpers that look may work.
    pub planning: bool,
    /// Plan mode counts for the turn that asks, now or later.
    pub plans: bool,
    /// What the owner said last in it.
    pub owner: &'a str,
    /// What is talked about in it.
    pub matter: &'a str,
    pub cancel: Option<&'a watch::Receiver<bool>>,
    pub args: &'a Value,
}

#[derive(Default)]
pub struct SubagentManager {
    pub tasks: RwLock<HashMap<String, Task>>,
    /// Something about a task changed (it ended, a place became free).
    changed: Notify,
}

/// The models a helper may run on, for the `spawn` tool: "name (Provider)".
fn model_roster(cfg: &crate::config::Config) -> String {
    let choices = crate::config::model_choices(cfg);
    let mut out: Vec<String> = choices.iter().take(24).map(|c| format!("{} ({})", c.name, crate::config::provider_label(&c.provider))).collect();
    if choices.len() > 24 {
        out.push(format!("… {} more", choices.len() - 24));
    }
    out.join(", ")
}

/// Definition of the `spawn` tool, with the agents and models there are.
pub fn tool_definition(scope: &WorkspaceScope, cfg: &crate::config::Config) -> Value {
    let project = std::path::Path::new(&scope.project_path);
    let mut defs = agent_defs::all(project, &crate::config::data_dir());
    // One whose file the owner's rules keep closed cannot be started, and what
    // is said of the others tells nothing out of closed files.
    if let Some(closed) = crate::rules::Closed::now(cfg, project).filter(|_| defs.iter().any(|d| d.source != "builtin")) {
        defs.retain(|d| d.source == "builtin" || !closed.holds(std::path::Path::new(&d.source)));
        for d in defs.iter_mut().filter(|d| d.source != "builtin") {
            let file = std::path::PathBuf::from(&d.source);
            d.description = closed.told(&file, std::mem::take(&mut d.description), project).unwrap_or_default();
        }
    }
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    let roster = model_roster(cfg);
    let model_help = if crate::config::model_choices(cfg).len() > 1 {
        format!(
            "Only when the user asked for another model, or asked you to pick fitting models for the helpers: one of {roster}. \
             Without it the agent runs on this chat's model."
        )
    } else {
        "Leave out: the agent runs on this chat's model.".to_string()
    };
    json!({ "type": "function", "function": {
        "name": "spawn",
        "description": format!(
            "Give a part of the work to an agent with a conversation of its own and get its report. Worth it for searches through many files, for reviews of finished work, and for side jobs that do not need this conversation; \
             not for one file or one command, which are faster done directly. Several calls in one reply run at the same time: independent questions, or changes in different files. \
             The agent knows nothing of this conversation: write down the goal, the paths, what is known already and what the report must contain. Only you see the report.\n\nAgents:\n{}",
            agent_defs::roster(&defs, 2_500)
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "The whole assignment, self-contained" },
                "agent": { "type": "string", "enum": names, "description": "Which agent (default: general)" },
                "label": { "type": "string", "description": "2 to 5 words for the user" },
                "background": { "type": "boolean", "description": "Do not wait: go on with other work, the report comes as a message" },
                "resume": { "type": "string", "description": "Id of an agent that has finished, to ask it more or let it go on" },
                "model": { "type": "string", "description": model_help }
            },
            "required": ["task"]
        }
    } })
}

impl SubagentManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// The `spawn` tool: starts or resumes a helper and waits for its report.
    pub async fn spawn(&self, state: &Arc<AppState>, c: Spawn<'_>) -> Result<String, String> {
        let s = |k: &str| c.args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let task = s("task");
        if task.is_empty() {
            return Err("missing 'task'".into());
        }
        let resume = s("resume");
        // One that is asked again knows what it is about.
        if resume.is_empty() && task.chars().count() < 16 {
            return Err("the task is too short for somebody who knows nothing of this conversation: write down the goal, the paths and what the report must contain".into());
        }
        let label = Some(s("label")).filter(|l| !l.is_empty()).unwrap_or_else(|| task.chars().take(48).collect());
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task_id = if resume.is_empty() {
            let defs = agent_defs::all(std::path::Path::new(&c.scope.project_path), &crate::config::data_dir());
            let wanted = Some(s("agent")).filter(|a| !a.is_empty()).unwrap_or_else(|| "general".into());
            let agent = agent_defs::find(&defs, &wanted).cloned().ok_or_else(|| format!("there is no agent '{wanted}'. Agents: {}", defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")))?;
            if c.planning && !agent.read_only {
                return Err(format!("not done, because plan mode is on and the agent '{}' could change something. Start one that only looks (explore, plan).", agent.name));
            }
            // The model asked for (by preset name, model id or "provider/model"),
            // else the agent file's, else the chat's own.
            let cfg = state.config.read().await.clone();
            if agent.source != "builtin" && crate::rules::Closed::now(&cfg, std::path::Path::new(&c.scope.project_path)).is_some_and(|k| k.holds(std::path::Path::new(&agent.source))) {
                return Err(format!("the owner's rules keep the file of the agent '{}' closed. Start another one, or do the work yourself.", agent.name));
            }
            let asked = s("model");
            let model = match crate::config::find_model_choice(&cfg, &asked) {
                Some(m) => m.name,
                None if !asked.is_empty() && !asked.eq_ignore_ascii_case("default") => {
                    return Err(format!("there is no model '{asked}'. Models: {}. Leave 'model' out for this chat's model.", model_roster(&cfg)));
                }
                None => agent.model.as_deref().and_then(|m| crate::config::find_model_choice(&cfg, m)).map(|m| m.name).unwrap_or_default(),
            };
            let task_id = format!("sub-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            state.temporary_chats.write().await.insert(
                task_id.clone(),
                TemporaryChat { scope: c.scope.clone(), model_messages: Vec::new(), archive: Default::default(), thread_events: Vec::new() },
            );
            let brief = Brief {
                task_id: task_id.clone(),
                agent,
                session_key: c.session_key.to_string(),
                chat_id: c.chat_id.to_string(),
                turn_id: c.turn_id.to_string(),
                can_ask: c.can_ask,
                plans: c.plans,
                model,
                owner: c.owner.to_string(),
                matter: c.matter.to_string(),
            };
            self.tasks.write().await.insert(task_id.clone(), Task {
                brief,
                label,
                task_description: task.clone(),
                state: "queued".into(),
                phase: "queued".into(),
                revision: 1,
                iteration: 0,
                created_at: now_s(),
                completed_at: None,
                result: None,
                error: None,
                tool_events: Vec::new(),
                usage: None,
                thread_events: Vec::new(),
                edited: Vec::new(),
                untold: false,
                waited_for: false,
                cancel: cancel_tx,
            });
            task_id
        } else {
            let mut tasks = self.tasks.write().await;
            let Some(t) = tasks.get_mut(&resume).filter(|t| t.brief.session_key == c.session_key) else {
                return Err(format!("there is no agent with the id '{resume}' any more: start a new one"));
            };
            if t.live() {
                return Err(format!("the agent {resume} is still at work; its report will come"));
            }
            if c.planning && !t.brief.agent.read_only {
                return Err(format!("not done, because plan mode is on and the agent {resume} could change something. Start one that only looks (explore, plan)."));
            }
            t.brief.turn_id = c.turn_id.to_string();
            t.brief.can_ask = c.can_ask;
            t.brief.plans = c.plans;
            t.brief.owner = c.owner.to_string();
            t.brief.matter = c.matter.to_string();
            (t.state, t.phase, t.cancel) = ("queued".into(), "queued".into(), cancel_tx);
            (t.result, t.error, t.completed_at) = (None, None, None);
            t.created_at = now_s();
            t.revision += 1;
            resume
        };
        self.show(state, &task_id).await;
        let background = c.args.get("background").and_then(Value::as_bool).unwrap_or(false);
        if !background {
            if let Some(t) = self.tasks.write().await.get_mut(&task_id) {
                t.waited_for = true;
            }
        }
        tokio::spawn(worker(state.clone(), task_id.clone(), task, cancel_rx));
        if background {
            return Ok(format!("The agent {task_id} is at work. Its report will come as a message: do not wait for it or ask about it; go on with other work, or end your reply."));
        }
        self.wait(state, &c, &task_id).await
    }

    /// Waits for a report. A message from the user, Stop or a very long time
    /// ends the wait; the helper then reports on its own.
    async fn wait(&self, state: &AppState, c: &Spawn<'_>, task_id: &str) -> Result<String, String> {
        let deadline = tokio::time::Instant::now() + LONGEST_WAIT;
        loop {
            let changed = self.changed.notified();
            let news = state.pending_notify.notified();
            {
                let mut tasks = self.tasks.write().await;
                let Some(t) = tasks.get_mut(task_id) else { return Err("the agent is gone".into()) };
                if !t.live() {
                    t.waited_for = false;
                    return if t.error.is_some() { Err(t.report()) } else { Ok(t.report()) };
                }
                let stopped = c.cancel.is_some_and(|c| *c.borrow());
                // (Not one that was written before this helper had even begun.)
                let user_waits = t.elapsed_seconds() >= crate::tools::shell::HEARD_AFTER.as_secs_f64() && crate::tools::shell::user_waits(state, c.chat_id);
                if stopped {
                    t.waited_for = false;
                    let _ = t.cancel.send(true);
                    return Err(crate::context::INTERRUPTED_TOOL_RESULT.into());
                }
                if user_waits || tokio::time::Instant::now() >= deadline {
                    t.waited_for = false;
                    return Ok(format!("{} The agent {task_id} goes on in the background; its report will come as a message.", if user_waits { "The user sent a message, so the wait ended early." } else { "It is taking very long." }));
                }
            }
            tokio::select! {
                _ = changed => {}
                _ = news => {}
                // Stop has no notification of its own.
                _ = tokio::time::sleep(Duration::from_millis(400)) => {}
            }
        }
    }

    /// Waits until fewer than the allowed number of helpers run. False when
    /// the helper was stopped while it waited.
    async fn take_place(&self, state: &AppState, task_id: &str, cancel: &watch::Receiver<bool>) -> bool {
        loop {
            let changed = self.changed.notified();
            let most = state.config.read().await.agents.defaults.max_concurrent_subagents.max(1) as usize;
            {
                let mut tasks = self.tasks.write().await;
                let running = tasks.values().filter(|t| matches!(t.state.as_str(), "running" | "stopping") && t.brief.task_id != task_id).count();
                if *cancel.borrow() {
                    return false;
                }
                if running < most {
                    if let Some(t) = tasks.get_mut(task_id) {
                        (t.state, t.phase) = ("running".into(), "starting".into());
                    }
                    return true;
                }
            }
            tokio::select! {
                _ = changed => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    /// What happens inside a helper: kept for its thread, summed up for the chat.
    pub(crate) async fn event(&self, state: &AppState, task_id: &str, event: &Value, keep: bool) {
        let mut show = false;
        if let Some(t) = self.tasks.write().await.get_mut(task_id) {
            if event.get("phase").and_then(Value::as_str) == Some("started") && event.get("event").and_then(Value::as_str) == Some("model_request") {
                t.iteration += 1;
                t.phase = "thinking".into();
                show = true;
            }
            if let Some(te) = event.pointer("/tool_events/0") {
                let (id, status) = (te.get("id").and_then(Value::as_str).unwrap_or(""), te.get("status").and_then(Value::as_str).unwrap_or(""));
                if status == "running" {
                    t.phase = format!("tool:{}", te.get("name").and_then(Value::as_str).unwrap_or(""));
                    t.tool_events.push(te.clone());
                } else if let Some(row) = t.tool_events.iter_mut().rev().find(|r| r.get("id").and_then(Value::as_str) == Some(id)) {
                    row["status"] = json!(status);
                }
                let extra = t.tool_events.len().saturating_sub(200);
                t.tool_events.drain(..extra);
                show = true;
            }
            for p in event.get("edits").and_then(Value::as_array).into_iter().flatten().filter_map(|e| e.get("path").and_then(Value::as_str)) {
                t.changed(PathBuf::from(p));
            }
            if keep {
                t.thread_events.push(event.clone());
                let extra = t.thread_events.len().saturating_sub(2_000);
                t.thread_events.drain(..extra);
            }
            t.revision += 1;
        }
        if show {
            self.show(state, task_id).await;
        }
    }

    /// Files a command of a helper has changed (`sed -i`, a formatter), in the
    /// chat's folder or not: the main agent's checks look at them as at those the
    /// helper's file tools have changed. (Not at thousands of them one by one: a
    /// check covers the project they are in.)
    pub(crate) async fn touched(&self, task_id: &str, files: &[PathBuf]) {
        const MOST: usize = 200;
        if let Some(t) = self.tasks.write().await.get_mut(task_id) {
            files.iter().take(MOST).for_each(|p| t.changed(p.clone()));
        }
    }

    /// Files helpers of this chat have changed since the last call ([`Task::edited`]).
    pub async fn take_edits(&self, session_key: &str) -> Vec<(PathBuf, SystemTime)> {
        // Half-done work is not checked: it is taken over with the report.
        self.tasks.write().await.values_mut().filter(|t| t.brief.session_key == session_key && !t.live()).flat_map(|t| std::mem::take(&mut t.edited)).collect()
    }

    /// Whether helpers of this chat have changed files since this was asked last:
    /// the one a report is about, or any that is done. A check of the main agent
    /// that was begun before has not seen them.
    pub async fn changed_files(&self, session_key: &str, report: Option<&str>) -> bool {
        let mut any = false;
        for t in self.tasks.write().await.values_mut().filter(|t| t.brief.session_key == session_key && !t.live() && report.is_none_or(|r| r.contains(&t.brief.task_id))) {
            any |= std::mem::take(&mut t.untold);
        }
        any
    }

    async fn show(&self, state: &AppState, task_id: &str) {
        let payload = self.tasks.read().await.get(task_id).map(|t| (t.brief.chat_id.clone(), t.brief.session_key.clone(), t.to_snapshot()));
        if let Some((chat_id, session_key, snap)) = payload {
            state.send_to_chat(&chat_id, &json!({ "event": "subagent_task", "session_key": session_key, "task": snap })).await;
        }
    }

    /// Edits of the main agent that were left unchecked because a helper still
    /// changes files: they come back with its report.
    pub async fn leave_edits(&self, session_key: &str, files: Vec<PathBuf>) {
        if let Some(t) = self.tasks.write().await.values_mut().find(|t| t.brief.session_key == session_key && t.live() && !t.brief.agent.read_only) {
            // (Whatever time they have, they are older than the turn that takes them over.)
            t.edited.extend(files.into_iter().map(|f| (f, SystemTime::UNIX_EPOCH)));
        }
    }

    /// A helper that may change files is at work for this session.
    pub async fn writing_for(&self, session_key: &str) -> bool {
        self.tasks.read().await.values().any(|t| t.brief.session_key == session_key && t.live() && !t.brief.agent.read_only)
    }

    /// Helpers of a session that have not finished yet.
    pub async fn running_for_session(&self, session_key: &str) -> usize {
        self.tasks.read().await.values().filter(|t| t.brief.session_key == session_key && t.live()).count()
    }

    pub async fn list_for_session(&self, session_key: &str) -> Vec<Value> {
        let guard = self.tasks.read().await;
        let mut items: Vec<&Task> = guard.values().filter(|t| t.brief.session_key == session_key).collect();
        items.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        items.into_iter().map(Task::to_snapshot).collect()
    }

    pub async fn thread_payload(&self, session_key: &str, task_id: &str) -> Option<Value> {
        let guard = self.tasks.read().await;
        let t = guard.get(task_id).filter(|t| t.brief.session_key == session_key)?;
        Some(json!({ "task": t.to_snapshot(), "events": t.thread_events, "revision": t.revision }))
    }

    pub async fn cancel_task(&self, state: &AppState, task_id: &str) -> Result<Value, String> {
        let snap = {
            let mut guard = self.tasks.write().await;
            let t = guard.get_mut(task_id).ok_or_else(|| format!("Unknown subagent task '{task_id}'"))?;
            let _ = t.cancel.send(true);
            if matches!(t.state.as_str(), "queued" | "running") {
                (t.state, t.phase) = ("stopping".into(), "stopping".into());
                t.revision += 1;
            }
            t.to_snapshot()
        };
        self.changed.notify_waiters();
        self.show(state, task_id).await;
        Ok(json!({ "ok": true, "task": snap }))
    }

    /// Stop in a chat stops its helpers too.
    pub async fn cancel_session(&self, state: &AppState, session_key: &str) {
        let live: Vec<String> = self.tasks.read().await.values().filter(|t| t.brief.session_key == session_key && t.live()).map(|t| t.brief.task_id.clone()).collect();
        for id in live {
            let _ = self.cancel_task(state, &id).await;
        }
    }

    /// The message that asked for them is gone from the chat: helpers begun since
    /// then (ms since the epoch) stop.
    pub async fn cancel_since(&self, state: &AppState, session_key: &str, at_ms: i64) {
        let live: Vec<String> = self.tasks.read().await.values().filter(|t| t.brief.session_key == session_key && t.live() && t.began_ms() >= at_ms).map(|t| t.brief.task_id.clone()).collect();
        for id in live {
            let _ = self.cancel_task(state, &id).await;
        }
    }

    /// Forgets the oldest finished helpers with their conversations.
    async fn prune(&self, state: &AppState) {
        let gone: Vec<String> = {
            let mut tasks = self.tasks.write().await;
            let mut done: Vec<(f64, String)> = tasks.values().filter(|t| !t.live() && !t.waited_for).map(|t| (t.completed_at.unwrap_or(0.0), t.brief.task_id.clone())).collect();
            done.sort_by(|a, b| b.0.total_cmp(&a.0));
            let gone: Vec<String> = done.into_iter().skip(KEEP_FINISHED).map(|(_, id)| id).collect();
            gone.iter().for_each(|id| {
                tasks.remove(id);
            });
            gone
        };
        for id in gone {
            state.temporary_chats.write().await.remove(&id);
            crate::tools::file_state::forget(&id);
        }
    }
}

/// Runs one helper to its end and sees to it that the report arrives.
async fn worker(state: Arc<AppState>, task_id: String, task: String, cancel: watch::Receiver<bool>) {
    let m = &state.subagents;
    let end = if m.take_place(&state, &task_id, &cancel).await {
        m.show(&state, &task_id).await;
        let brief = m.tasks.read().await.get(&task_id).map(|t| t.brief.clone());
        match brief {
            Some(b) => Some(crate::agent::run_sub(state.clone(), b, task, cancel.clone()).await),
            None => return,
        }
    } else {
        None
    };
    let report = {
        let mut tasks = m.tasks.write().await;
        let Some(t) = tasks.get_mut(&task_id) else { return };
        t.completed_at = Some(now_s());
        t.revision += 1;
        match end {
            Some((r, usage)) => {
                t.usage = Some(usage);
                match r.outcome.as_str() {
                    "completed" => {
                        (t.state, t.phase) = ("done".into(), "complete".into());
                        t.result = Some(r.text);
                    }
                    "cancelled" => (t.state, t.phase) = ("cancelled".into(), "cancelled".into()),
                    _ => {
                        (t.state, t.phase) = ("error".into(), "error".into());
                        t.error = Some(r.failure.unwrap_or_else(|| "unknown error".into()));
                    }
                }
            }
            None => (t.state, t.phase) = ("cancelled".into(), "cancelled".into()),
        }
        // Nobody waits for it: it is told. Stopped helpers have nothing to say.
        (!t.waited_for && t.state != "cancelled").then(|| (t.brief.session_key.clone(), t.label.clone(), t.state == "done", t.report(), t.began_ms()))
    };
    m.changed.notify_waiters();
    m.show(&state, &task_id).await;
    m.prune(&state).await;
    if let Some((session_key, label, ok, text, began_ms)) = report {
        let shown = if ok { say!("Background task finished: {label}", "Việc chạy nền đã xong: {label}") } else { say!("Background task failed: {label}", "Việc chạy nền bị lỗi: {label}") };
        let text = format!("[Report of a background agent. This is an automatic message, not the user.]\n{text}\n\nTell the user what matters in it, in your own words, if they are waiting for it; check what it claims before you build on it.");
        let input = TurnInput { began_ms, ..TurnInput::background(InputOrigin::Subagent, shown, text) };
        tokio::spawn(async move {
            crate::agent::deliver_background(&state, &session_key, input).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(state: &str, iteration: u32) -> Task {
        let brief = Brief { task_id: "sub-1".into(), agent: AgentDef { name: "general".into(), ..Default::default() }, session_key: "websocket:c".into(), chat_id: "c".into(), turn_id: "t".into(), can_ask: false, plans: false, model: String::new(), owner: String::new(), matter: String::new() };
        Task {
            brief,
            label: "tidy".into(),
            task_description: "Tidy the folder".into(),
            state: state.into(),
            phase: String::new(),
            revision: 1,
            iteration,
            created_at: now_s(),
            completed_at: Some(now_s()),
            result: None,
            error: None,
            tool_events: Vec::new(),
            usage: None,
            thread_events: Vec::new(),
            edited: Vec::new(),
            untold: false,
            waited_for: false,
            cancel: watch::channel(false).0,
        }
    }

    #[tokio::test]
    async fn files_a_helper_changed_are_news_once_with_its_report() {
        let m = SubagentManager::new();
        m.tasks.write().await.insert("sub-1".into(), Task { untold: true, ..task("running", 3) });
        // Nobody knows of them before it is done, nor by the report of another one.
        assert!(!m.changed_files("websocket:c", None).await);
        m.tasks.write().await.get_mut("sub-1").unwrap().state = "done".into();
        assert!(!m.changed_files("websocket:c", Some("[general agent \"tidy\", 3 steps, 2 s, id sub-2]")).await);
        assert!(!m.changed_files("websocket:other", None).await);
        let report = m.tasks.read().await["sub-1"].report();
        assert!(m.changed_files("websocket:c", Some(&report)).await);
        assert!(!m.changed_files("websocket:c", Some(&report)).await && !m.changed_files("websocket:c", None).await);
    }

    /// A README or a changelog is no reason to run a check again that was begun
    /// before; the main agent's checks hear of the file all the same.
    #[tokio::test]
    async fn a_text_for_people_makes_no_check_old() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        for (files, news) in [(vec!["C:\\p\\README.md", "C:\\p\\CHANGELOG"], false), (vec!["C:\\p\\b.rs"], true), (vec!["C:\\p\\b.rs", "C:\\p\\README.md"], true), (vec!["C:\\p\\requirements.txt"], true)] {
            let m = SubagentManager::new();
            m.tasks.write().await.insert("sub-1".into(), task("done", 3));
            for f in &files {
                m.event(&state, "sub-1", &json!({ "event": "file_edit", "edits": [{ "path": f }] }), false).await;
            }
            assert_eq!(m.changed_files("websocket:c", None).await, news, "{files:?}");
            assert_eq!(m.take_edits("websocket:c").await.len(), files.len());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// What a command of a helper has changed counts as the work of its file tools
    /// does, once each, in the chat's folder or not.
    #[tokio::test]
    async fn files_a_helpers_command_changed_are_told_too() {
        let m = SubagentManager::new();
        m.tasks.write().await.insert("sub-1".into(), task("running", 3));
        let p = |f: &str| PathBuf::from(f);
        let began = SystemTime::now() - Duration::from_secs(1);
        m.touched("sub-1", &[p(r"C:\p\src\b.rs"), p(r"C:\other\c.rs")]).await;
        m.touched("sub-1", &[p(r"C:\p\src\b.rs")]).await;
        m.touched("sub-1", &[]).await;
        let mut tasks = m.tasks.write().await;
        let t = tasks.get_mut("sub-1").unwrap();
        assert!(t.report().contains(r"changed by then: C:\p\src\b.rs, C:\other\c.rs"), "{}", t.report());
        t.state = "done".into();
        drop(tasks);
        assert!(m.changed_files("websocket:c", None).await);
        // (With the time from which on the time of such a file is to be believed.)
        let (files, since): (Vec<PathBuf>, Vec<SystemTime>) = m.take_edits("websocket:c").await.into_iter().unzip();
        assert_eq!(files, [p(r"C:\p\src\b.rs"), p(r"C:\other\c.rs")]);
        assert!(since.iter().all(|t| (began..=SystemTime::now()).contains(t)), "{since:?}");
        // Nothing has changed: nothing to check. A formatter that went over all of it.
        m.touched("sub-1", &[]).await;
        assert!(!m.changed_files("websocket:c", None).await);
        let all: Vec<PathBuf> = (0..500).map(|i| p(&format!(r"C:\p\f{i}.rs"))).collect();
        m.touched("sub-1", &all).await;
        assert_eq!(m.take_edits("websocket:c").await.len(), 200);
    }

    #[test]
    fn a_helper_that_broke_off_says_what_it_leaves_behind() {
        let mut t = task("error", 12);
        t.error = Some("the server did not answer".into());
        t.edited = [r"\\?\C:\p\a.rs", "b.rs"].map(|f| (PathBuf::from(f), SystemTime::now())).into();
        let r = t.report();
        assert!(r.contains("It failed: the server did not answer") && r.contains(r"changed by then: C:\p\a.rs, b.rs") && r.contains("resume \"sub-1\""), "{r}");
        // Nothing done yet: nothing to go on from.
        t.iteration = 1;
        t.edited.clear();
        assert!(!t.report().contains("resume") && !t.report().contains("Files"), "{}", t.report());
        let t = task("cancelled", 5);
        assert!(t.report().contains("stopped before it had a result") && t.report().contains("resume"));
        let mut t = task("done", 5);
        t.result = Some("All tidy.".into());
        assert!(t.report().contains("All tidy.") && !t.report().contains("kept"));
    }

    #[tokio::test]
    async fn a_helper_that_is_asked_again_may_be_told_in_few_words() {
        let root = std::env::temp_dir().join(format!("puni-sub-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let state = Arc::new(AppState::new(crate::config::Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap()));
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        let ask = |args: Value| {
            let (state, scope) = (state.clone(), scope.clone());
            async move {
                let c = Spawn { session_key: "websocket:c", chat_id: "c", turn_id: "t", scope: &scope, can_ask: false, planning: false, plans: false, owner: "", matter: "", cancel: None, args: &args };
                state.subagents.spawn(&state, c).await.unwrap_err()
            }
        };
        assert!(ask(json!({ "task": "go on" })).await.contains("too short"));
        // The words are enough; that one is not there any more.
        let e = ask(json!({ "task": "go on", "resume": "sub-gone" })).await;
        assert!(e.contains("no agent with the id 'sub-gone'"), "{e}");
        let _ = std::fs::remove_dir_all(root);
    }
}
