//! A small Agent Client Protocol client (agentclientprotocol.com, protocol
//! version 1): JSON-RPC 2.0, one message per line over the agent's stdio.
//! PUNI starts the agent (`agy acp`, `kiro-cli acp`, `kimi acp` …), opens a
//! session in the working folder, sends the task as one prompt and collects
//! the streamed `session/update`s until the prompt returns its `stopReason`.
//!
//! The agent may ask PUNI to read or write files (`fs/read_text_file`,
//! `fs/write_text_file`, kept inside the workspace when it is restricted)
//! and for permission (`session/request_permission`: allowed once, or
//! rejected for read-only tasks). Sign-in stays with the agent: when it
//! reports that authentication is required, the user signs in with its own CLI.

use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::cli_agents::{CliAgent, RunOutcome};
use crate::state::WorkspaceScope;

pub const PROTOCOL_VERSION: u64 = 1;

/// What the session has produced so far.
#[derive(Default)]
pub struct AcpState {
    pub out: RunOutcome,
    current: String,
    answers: Vec<String>,
}

impl AcpState {
    /// Applies one `session/update`; returns a progress line to show.
    pub fn update(&mut self, update: &Value) -> Option<String> {
        let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(t) = update.pointer("/content/text").and_then(Value::as_str) {
                    self.current.push_str(t);
                }
                None
            }
            "tool_call" => {
                self.flush();
                let title = update.get("title").and_then(Value::as_str).unwrap_or("tool").to_string();
                let title: String = title.chars().take(120).collect();
                self.out.steps.push(title.clone());
                Some(title)
            }
            "tool_call_update" if update.get("status").and_then(Value::as_str) == Some("failed") => {
                let title = update.get("title").and_then(Value::as_str).unwrap_or("a tool call");
                Some(format!("failed: {title}"))
            }
            "plan" => {
                let entries = update.get("entries").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                (entries > 0).then(|| format!("plan with {entries} steps"))
            }
            _ => None,
        }
    }

    fn flush(&mut self) {
        if !self.current.trim().is_empty() {
            self.answers.push(std::mem::take(&mut self.current));
        }
        self.current.clear();
    }

    pub fn finish(mut self) -> RunOutcome {
        self.flush();
        self.out.text = self.answers.last().cloned().unwrap_or_default();
        self.out
    }
}

/// The answer to an agent's permission request: the first "allow once"
/// option (or any allow), or a reject when the task is read-only.
pub fn pick_permission(options: &[Value], read_only: bool) -> Value {
    let find = |prefix: &str| options.iter().find(|o| o.get("kind").and_then(Value::as_str).is_some_and(|k| k.starts_with(prefix)));
    let chosen = if read_only {
        find("reject_once").or_else(|| find("reject"))
    } else {
        find("allow_once").or_else(|| find("allow"))
    };
    match chosen.and_then(|o| o.get("optionId").cloned()) {
        Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

fn rpc_error(code: i64, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

/// `fs/read_text_file` and `fs/write_text_file`, inside the workspace scope.
pub fn handle_fs(method: &str, params: &Value, scope: &WorkspaceScope, read_only: bool) -> Result<Value, Value> {
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    let resolved = crate::workspaces::resolve_scoped_path(path, scope).map_err(|(_, m)| rpc_error(-32602, &m))?;
    match method {
        "fs/read_text_file" => {
            let text = std::fs::read_to_string(&resolved).map_err(|e| rpc_error(-32603, &e.to_string()))?;
            let start = params.get("line").and_then(Value::as_u64).unwrap_or(1).max(1) as usize - 1;
            let limit = params.get("limit").and_then(Value::as_u64).map(|l| l as usize);
            let content = if start == 0 && limit.is_none() {
                text
            } else {
                text.lines().skip(start).take(limit.unwrap_or(usize::MAX)).collect::<Vec<_>>().join("\n")
            };
            Ok(json!({ "content": content }))
        }
        "fs/write_text_file" => {
            if read_only {
                return Err(rpc_error(-32000, "this task is read-only"));
            }
            let content = params.get("content").and_then(Value::as_str).unwrap_or("");
            // (In the words of Windows: by them `rules::locks` knows a file it holds.)
            crate::tools::text_file::write_unless_held(&resolved, content.as_bytes()).map_err(|e| rpc_error(-32603, &e.to_string()))?;
            Ok(Value::Null)
        }
        _ => Err(rpc_error(-32601, "method not found")),
    }
}

/// [`handle_fs`] on a thread that may wait: a file somebody holds is tried again.
async fn answer_fs(method: &str, params: Value, scope: &WorkspaceScope, read_only: bool) -> Result<Value, Value> {
    let (method, scope) = (method.to_string(), scope.clone());
    tokio::task::spawn_blocking(move || handle_fs(&method, &params, &scope, read_only)).await.unwrap_or_else(|e| Err(rpc_error(-32603, &e.to_string())))
}

/// Runs one task over ACP.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    agent: &CliAgent,
    exe: &Path,
    cwd: &Path,
    task: &str,
    full_access: bool,
    read_only: bool,
    timeout: Duration,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
    warden: Option<std::sync::Arc<dyn crate::proc::Warden>>,
    progress: impl Fn(&str),
) -> Result<RunOutcome, String> {
    let scope = WorkspaceScope::new(&cwd.to_string_lossy(), !full_access);
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(agent.acp)
        .current_dir(cwd)
        .env("PWD", cwd)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let (mut child, job) = crate::proc::start(&mut cmd, warden).map_err(|e| format!("could not start {}: {e}", agent.label))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
    let stderr = child.stderr.take();
    let err_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(e) = stderr {
            let mut l = BufReader::new(e).lines();
            while let Ok(Some(x)) = l.next_line().await {
                if buf.len() < 20_000 {
                    buf.push_str(&x);
                    buf.push('\n');
                }
            }
        }
        buf
    });

    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut state = AcpState::default();
    let mut next_id: u64 = 0;
    let mut session_id = String::new();

    // Sends a request and pumps messages until its response arrives.
    macro_rules! call {
        ($method:expr, $params:expr) => {{
            next_id += 1;
            let id = next_id;
            let msg = json!({ "jsonrpc": "2.0", "id": id, "method": $method, "params": $params });
            stdin.write_all(format!("{msg}\n").as_bytes()).await.map_err(|e| format!("{} closed its input: {e}", agent.label))?;
            let _ = stdin.flush().await;
            let result: Result<Value, Value> = loop {
                let cancelled = async {
                    match cancel.as_mut() {
                        Some(rx) => loop {
                            if *rx.borrow() {
                                return;
                            }
                            if rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        },
                        None => std::future::pending::<()>().await,
                    }
                };
                let line = tokio::select! {
                    l = lines.next_line() => l,
                    _ = tokio::time::sleep_until(deadline) => break Err(json!({ "message": "timed out" })),
                    _ = cancelled => {
                        if !session_id.is_empty() {
                            let note = json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session_id } });
                            let _ = stdin.write_all(format!("{note}\n").as_bytes()).await;
                        }
                        break Err(json!({ "message": "was stopped" }));
                    }
                };
                let Ok(Some(line)) = line else { break Err(json!({ "message": "the agent exited" })) };
                let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
                if let Some(method) = v.get("method").and_then(Value::as_str) {
                    let params = v.get("params").cloned().unwrap_or(Value::Null);
                    match v.get("id").cloned() {
                        // A request from the agent: answer it.
                        Some(req_id) => {
                            let reply = match method {
                                "session/request_permission" => {
                                    let opts = params.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
                                    if let Some(t) = params.pointer("/toolCall/title").and_then(Value::as_str) {
                                        progress(&format!("allowed: {t}"));
                                    }
                                    json!({ "jsonrpc": "2.0", "id": req_id, "result": pick_permission(&opts, read_only) })
                                }
                                "fs/read_text_file" | "fs/write_text_file" => match answer_fs(method, params, &scope, read_only).await {
                                    Ok(r) => json!({ "jsonrpc": "2.0", "id": req_id, "result": r }),
                                    Err(e) => json!({ "jsonrpc": "2.0", "id": req_id, "error": e }),
                                },
                                _ => json!({ "jsonrpc": "2.0", "id": req_id, "error": rpc_error(-32601, "method not supported by PUNI") }),
                            };
                            let _ = stdin.write_all(format!("{reply}\n").as_bytes()).await;
                            let _ = stdin.flush().await;
                        }
                        // A notification.
                        None => {
                            if method == "session/update" {
                                if let Some(p) = params.get("update").and_then(|u| state.update(u)) {
                                    progress(&p);
                                }
                            }
                        }
                    }
                    continue;
                }
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    break match v.get("error") {
                        Some(e) => Err(e.clone()),
                        None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                    };
                }
            };
            result
        }};
    }

    let outcome: Result<(), String> = async {
        let init = call!(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": !read_only }, "terminal": false },
                "clientInfo": { "name": "PUNI", "version": env!("CARGO_PKG_VERSION") }
            })
        )
        .map_err(|e| format!("{} did not start an ACP session: {}", agent.label, e.get("message").and_then(Value::as_str).unwrap_or("")))?;
        let auth_methods = init.get("authMethods").and_then(Value::as_array).cloned().unwrap_or_default();
        let new_session = |cwd: &Path| json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] });
        let mut session = call!("session/new", new_session(cwd));
        if let Err(e) = &session {
            let auth_needed = e.get("code").and_then(Value::as_i64) == Some(-32000) || e.get("message").and_then(Value::as_str).is_some_and(|m| m.to_ascii_lowercase().contains("auth"));
            // An agent-handled sign-in (it may reuse a stored login) is tried once.
            let agent_method = auth_methods.iter().find(|m| m.get("type").and_then(Value::as_str).is_none_or(|t| t == "agent"));
            if auth_needed {
                if let Some(m) = agent_method.and_then(|m| m.get("id").cloned()) {
                    if call!("authenticate", json!({ "methodId": m })).is_ok() {
                        session = call!("session/new", new_session(cwd));
                    }
                }
            }
        }
        let session = session.map_err(|e| {
            let msg = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            if msg.to_ascii_lowercase().contains("auth") || e.get("code").and_then(Value::as_i64) == Some(-32000) {
                format!("{} needs you to sign in first: run `{}` in a terminal (Settings → Coding → Sign in).", agent.label, agent.login)
            } else {
                format!("{} could not open a session: {msg}", agent.label)
            }
        })?;
        session_id = session.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
        if session_id.is_empty() {
            return Err(format!("{} returned no session id", agent.label));
        }
        state.out.session_id = session_id.clone();
        let res = call!("session/prompt", json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": task }] }));
        match res {
            Ok(r) => {
                let stop = r.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
                if !matches!(stop, "end_turn") {
                    state.out.is_error = stop != "max_tokens";
                    state.out.steps.push(format!("stopped: {stop}"));
                }
                Ok(())
            }
            Err(e) => Err(format!("{} {}", agent.label, e.get("message").and_then(Value::as_str).unwrap_or("failed"))),
        }
    }
    .await;

    drop(stdin);
    if let Some(j) = &job {
        j.terminate();
    }
    let _ = child.kill().await;
    let stderr_text = err_task.await.unwrap_or_default();
    let mut out = state.finish();
    if let Err(e) = outcome {
        out.is_error = true;
        out.text = if out.text.trim().is_empty() {
            let tail: Vec<&str> = stderr_text.lines().rev().take(15).collect::<Vec<_>>().into_iter().rev().collect();
            format!("{e} after {} s.\n{}", started.elapsed().as_secs(), tail.join("\n"))
        } else {
            format!("{e} after {} s. Partial result:\n{}", started.elapsed().as_secs(), out.text)
        };
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_build_the_answer() {
        let mut s = AcpState::default();
        s.update(&json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Looking " } }));
        s.update(&json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "around." } }));
        assert_eq!(s.update(&json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read src/a.rs", "status": "pending" })).as_deref(), Some("Read src/a.rs"));
        s.update(&json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Done." } }));
        let o = s.finish();
        assert_eq!(o.text, "Done.");
        assert_eq!(o.steps, ["Read src/a.rs"]);
    }

    #[test]
    fn permissions_and_files() {
        let opts = vec![json!({ "optionId": "a", "kind": "allow_always" }), json!({ "optionId": "b", "kind": "allow_once" }), json!({ "optionId": "c", "kind": "reject_once" })];
        assert_eq!(pick_permission(&opts, false)["outcome"]["optionId"], "b");
        assert_eq!(pick_permission(&opts, true)["outcome"]["optionId"], "c");
        assert_eq!(pick_permission(&[], false)["outcome"]["outcome"], "cancelled");

        let root = std::env::temp_dir().join(format!("punibot-acp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        let file = root.join("a.txt").to_string_lossy().to_string();
        assert!(handle_fs("fs/write_text_file", &json!({ "path": file, "content": "1\n2\n3" }), &scope, true).is_err());
        handle_fs("fs/write_text_file", &json!({ "path": file, "content": "1\n2\n3" }), &scope, false).unwrap();
        let r = handle_fs("fs/read_text_file", &json!({ "path": file, "line": 2, "limit": 1 }), &scope, false).unwrap();
        assert_eq!(r["content"], "2");
        let outside = std::env::temp_dir().join("punibot-acp-outside.txt").to_string_lossy().to_string();
        assert!(handle_fs("fs/read_text_file", &json!({ "path": outside }), &scope, false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
