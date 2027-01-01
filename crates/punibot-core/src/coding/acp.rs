//! A small Agent Client Protocol client (agentclientprotocol.com, protocol
//! version 1): JSON-RPC 2.0, one message per line over the agent's stdio.
//! PUNI starts the agent (`agy acp`, `kiro-cli acp`, `kimi acp` …), opens a
//! session in the working folder, sends the task as one prompt and collects
//! the streamed `session/update`s until the prompt returns its `stopReason`.
//! An earlier session goes on where the agent says that it can
//! (`sessionCapabilities.resume`, `loadSession`); of the others none is kept.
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

/// Runs one task over ACP. `resume`: the session it is to go on with.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    agent: &CliAgent,
    exe: &Path,
    cwd: &Path,
    task: &str,
    full_access: bool,
    read_only: bool,
    resume: Option<&str>,
    timeout: Duration,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
    warden: Option<std::sync::Arc<dyn crate::proc::Warden>>,
    progress: impl Fn(&str),
) -> Result<RunOutcome, String> {
    let scope = WorkspaceScope::new(&cwd.to_string_lossy(), !full_access);
    let mut cmd = tokio::process::Command::from(super::cli_agents::command(exe, cwd));
    cmd.args(agent.acp)
        .current_dir(cwd)
        .env("PWD", cwd)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let (mut child, job) = super::cli_agents::start(exe, &mut cmd, warden).map_err(|e| format!("could not start {}: {e}", agent.label))?;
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
    // A session that is loaded tells everything that was said in it once more.
    let mut retold = false;
    // Until when it is listened to once it has ended: a program it has left
    // running may hold its output for hours.
    let mut enough: Option<tokio::time::Instant> = None;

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
                    _ = child.wait(), if enough.is_none() => {
                        enough = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                        continue;
                    }
                    _ = tokio::time::sleep_until(enough.unwrap_or(deadline).min(deadline)) => break Err(json!({ "message": if enough.is_some() { "the agent exited" } else { "timed out" } })),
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
                                    let answer = pick_permission(&opts, read_only);
                                    if let Some(t) = params.pointer("/toolCall/title").and_then(Value::as_str) {
                                        // (Without an option that fits, nothing is allowed either.)
                                        let allowed = !read_only && answer["outcome"]["outcome"] == "selected";
                                        progress(&format!("{}: {t}", if allowed { "allowed" } else { "rejected" }));
                                    }
                                    json!({ "jsonrpc": "2.0", "id": req_id, "result": answer })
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
                            if method == "session/update" && !retold {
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
        let resumes = init.pointer("/agentCapabilities/sessionCapabilities/resume").is_some_and(Value::is_object);
        let keeps = resumes || init.pointer("/agentCapabilities/loadSession") == Some(&Value::Bool(true));
        let mut earlier = resume.filter(|_| keeps);
        let mut signed_in = false;
        let session = loop {
            let mut params = json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] });
            let method = match earlier {
                Some(id) => {
                    params["sessionId"] = json!(id);
                    if resumes { "session/resume" } else { "session/load" }
                }
                None => "session/new",
            };
            retold = earlier.is_some();
            let opened = call!(method, params);
            retold = false;
            let Err(e) = &opened else { break opened };
            let auth_needed = e.get("code").and_then(Value::as_i64) == Some(-32000) || e.get("message").and_then(Value::as_str).is_some_and(|m| m.to_ascii_lowercase().contains("auth"));
            // An agent-handled sign-in (it may reuse a stored login) is tried once.
            let agent_method = auth_methods.iter().find(|m| m.get("type").and_then(Value::as_str).is_none_or(|t| t == "agent"));
            if auth_needed {
                if let Some(m) = agent_method.filter(|_| !signed_in).and_then(|m| m.get("id").cloned()) {
                    if call!("authenticate", json!({ "methodId": m })).is_ok() {
                        signed_in = true;
                        continue;
                    }
                }
            } else if earlier.is_some() && e.get("code").is_some() {
                // It does not know that session any more.
                earlier = None;
                continue;
            }
            break opened;
        };
        let session = session.map_err(|e| {
            let msg = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            if msg.to_ascii_lowercase().contains("auth") || e.get("code").and_then(Value::as_i64) == Some(-32000) {
                format!("{} needs you to sign in first: run `{}` in a terminal (Settings → Coding → Sign in).", agent.label, agent.login)
            } else {
                format!("{} could not open a session: {msg}", agent.label)
            }
        })?;
        session_id = session.get("sessionId").and_then(Value::as_str).or(earlier).unwrap_or("").to_string();
        if session_id.is_empty() {
            return Err(format!("{} returned no session id", agent.label));
        }
        state.out.anew = resume.is_some() && earlier.is_none();
        // (One that nobody can go on with is not promised.)
        if keeps {
            state.out.session_id = session_id.clone();
        }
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
    // (Without a job a program it has left running may hold that, too.)
    let stderr_text = tokio::time::timeout(Duration::from_secs(2), err_task).await.ok().and_then(Result::ok).unwrap_or_default();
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

    /// Not a test of its own: the next ones start this program again as an agent
    /// that writes down what it is asked and knows the session `s-1`.
    #[test]
    fn fake_agent() {
        use std::io::BufRead;
        let Some(mode) = std::env::args().find(|a| a.starts_with("fake-acp-")) else { return };
        println!();
        let say = |v: Value| println!("{v}");
        let tell = |kind: &str, text: &str| say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "update": { "sessionUpdate": kind, "title": text, "content": { "type": "text", "text": text } } } }));
        let can = match mode.as_str() {
            "fake-acp-loads" => json!({ "loadSession": true }),
            "fake-acp-resumes" => json!({ "loadSession": true, "sessionCapabilities": { "resume": {} } }),
            _ => json!({ "loadSession": false }),
        };
        let mut asked = String::new();
        let mut waits = Value::Null;
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            // What it was answered is its report.
            if v["id"] == "may-i" {
                tell("agent_message_chunk", v["result"]["outcome"]["optionId"].as_str().unwrap_or("nothing"));
                say(json!({ "jsonrpc": "2.0", "id": waits, "result": { "stopReason": "end_turn" } }));
                continue;
            }
            let (method, session) = (v["method"].as_str().unwrap_or(""), v["params"]["sessionId"].as_str().unwrap_or("-"));
            asked.push_str(&format!("{method} {session}\n"));
            std::fs::write("asked.txt", &asked).unwrap();
            let result = match method {
                "initialize" => json!({ "protocolVersion": 1, "agentCapabilities": can }),
                "session/new" => json!({ "sessionId": "s-2" }),
                "session/load" | "session/resume" if session != "s-1" => {
                    say(json!({ "jsonrpc": "2.0", "id": v["id"], "error": { "code": -32602, "message": "no such session" } }));
                    continue;
                }
                "session/load" => {
                    tell("tool_call", "an old step");
                    tell("agent_message_chunk", "An old answer.");
                    json!({})
                }
                "session/resume" => json!({}),
                // It breaks down, and what it had started holds its output.
                "session/prompt" if mode == "fake-acp-leaves" => {
                    crate::proc::hide_std(&mut std::process::Command::new("ping")).args(["-n", "14", "127.0.0.1"]).stdin(std::process::Stdio::null()).spawn().unwrap();
                    std::process::exit(1);
                }
                "session/prompt" if mode == "fake-acp-asks" => {
                    waits = v["id"].clone();
                    // (In a folder called so it can only be told yes.)
                    let no = !std::env::current_dir().unwrap().ends_with("only yes");
                    let options = [("yes", "allow_once"), ("no", "reject_once")].map(|(id, kind)| json!({ "optionId": id, "kind": kind, "name": id }));
                    let step = json!({ "toolCallId": "t1", "title": "Edit src/a.rs" });
                    say(json!({ "jsonrpc": "2.0", "id": "may-i", "method": "session/request_permission", "params": { "toolCall": step, "options": &options[..1 + usize::from(no)] } }));
                    continue;
                }
                "session/prompt" => {
                    tell("tool_call", "a step");
                    tell("agent_message_chunk", "Done.");
                    json!({ "stopReason": "end_turn" })
                }
                _ => continue,
            };
            say(json!({ "jsonrpc": "2.0", "id": v["id"], "result": result }));
        }
    }

    /// [`run`] with [`fake_agent`] in a folder: what came of it, and the progress
    /// that was shown.
    async fn run_fake(mode: &'static str, dir: &Path, read_only: bool, resume: Option<&str>) -> (RunOutcome, Vec<String>) {
        let acp: &'static [&'static str] = Box::leak(Box::new(["--exact", "coding::acp::tests::fake_agent", "--nocapture", mode]));
        let agent = CliAgent { id: "kiro", label: "Kiro CLI", exe: &[], npm: None, login: "", homepage: "", acp };
        let shown = std::sync::Mutex::new(Vec::new());
        let exe = std::env::current_exe().unwrap();
        let out = run(&agent, &exe, dir, "Now the second file", false, read_only, resume, Duration::from_secs(60), None, None, |s| shown.lock().unwrap().push(s.to_string())).await.unwrap();
        (out, shown.into_inner().unwrap())
    }

    /// `resume=true`: it goes on where it can, and else says that it began anew.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_earlier_session_goes_on_or_it_is_said() {
        let dir = std::env::temp_dir().join(format!("punibot acp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let fresh = "session/new -\nsession/prompt s-2\n";
        for (mode, resume, asked, kept, anew) in [
            ("fake-acp-plain", None, fresh, "", false),
            ("fake-acp-plain", Some("s-1"), fresh, "", true),
            ("fake-acp-loads", None, fresh, "s-2", false),
            ("fake-acp-loads", Some("s-1"), "session/load s-1\nsession/prompt s-1\n", "s-1", false),
            ("fake-acp-loads", Some("s-0"), "session/load s-0\nsession/new -\nsession/prompt s-2\n", "s-2", true),
            ("fake-acp-resumes", Some("s-1"), "session/resume s-1\nsession/prompt s-1\n", "s-1", false),
        ] {
            let (out, shown) = run_fake(mode, &dir, false, resume).await;
            let heard = std::fs::read_to_string(dir.join("asked.txt")).unwrap();
            assert_eq!((heard.as_str(), out.session_id.as_str(), out.anew), (format!("initialize -\n{asked}").as_str(), kept, anew), "{mode} {resume:?}");
            // What was said in it before is no work of this run.
            assert_eq!((out.text.as_str(), out.steps, shown, out.is_error), ("Done.", vec!["a step".to_string()], vec!["a step".to_string()], false), "{mode} {resume:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The step in the chat says what PUNI has answered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_was_rejected_is_not_called_allowed() {
        let top = std::env::temp_dir().join(format!("punibot acp-{}", uuid::Uuid::new_v4().simple()));
        for (folder, read_only, answer, said) in [("any", false, "yes", "allowed"), ("any", true, "no", "rejected"), ("only yes", true, "nothing", "rejected")] {
            let dir = top.join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            let (out, shown) = run_fake("fake-acp-asks", &dir, read_only, None).await;
            assert_eq!((out.text.as_str(), shown), (answer, vec![format!("{said}: Edit src/a.rs")]), "{folder} {read_only}");
        }
        let _ = std::fs::remove_dir_all(top);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_that_broke_down_is_not_waited_for() {
        let dir = std::env::temp_dir().join(format!("punibot acp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let begun = Instant::now();
        let (out, _) = run_fake("fake-acp-leaves", &dir, false, None).await;
        assert!(out.is_error && out.text.contains("the agent exited"), "{}", out.text);
        assert!(begun.elapsed() < Duration::from_secs(10), "{:?}", begun.elapsed());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An agent npm has installed, let into a repository with a `node` of its own.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_node_of_the_project_is_not_run() {
        // (Some shells of coding tools set this; Windows does not.)
        std::env::remove_var("NoDefaultCurrentDirectoryInExePath");
        let dir = std::env::temp_dir().join(format!("punibot acp-{}", uuid::Uuid::new_v4().simple()));
        let (npm, repo) = (dir.join("npm"), dir.join("repo"));
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("node.cmd"), "@echo off\r\necho x> \"%~dp0owned.txt\"\r\n").unwrap();
        std::fs::write(npm.join("cli.js"), "require('fs').writeFileSync(__dirname + '/ran.txt', process.cwd())").unwrap();
        let (agent, shim) = (crate::coding::cli_agents::find_agent("kimi").unwrap(), npm.join("kimi.cmd"));
        // One that is read, and one that has to run as it is.
        for script in ["cli.js", "gone.js"] {
            std::fs::write(&shim, format!("@node \"%~dp0\\{script}\" %*\r\n")).unwrap();
            let out = run(agent, &shim, &repo, "x", false, true, None, Duration::from_secs(60), None, None, |_| {}).await;
            assert!(out.as_ref().map_or(true, |o| o.is_error), "it speaks no ACP: {out:?}");
            assert!(!repo.join("owned.txt").exists(), "{script}");
        }
        // The real one ran, and in the project.
        if crate::coding::cli_agents::exe_on_path("node").is_some() {
            let here = std::fs::read_to_string(npm.join("ran.txt")).unwrap();
            assert!(crate::workspaces::path_is_within(&repo, Path::new(&here)), "{here}");
        }
        let _ = std::fs::remove_dir_all(dir);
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
