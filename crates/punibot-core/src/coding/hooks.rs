//! Hooks: the user's own commands run before a tool call (`preTool`, may
//! block it), after it (`postTool`, may add notes to its result) and when a
//! turn ends (`stop`). Modelled on aizen's hooks and Claude Code's.
//!
//! Configured only in the user's `config.json` (`tools.coding.hooks`), never
//! from a repository, so a cloned project cannot run commands by itself:
//!
//! ```json
//! "hooks": {
//!   "preTool":  [{ "match": "exec", "run": "python C:/hooks/guard.py", "timeoutSecs": 30 }],
//!   "postTool": [{ "match": "write_file|edit_file|apply_patch", "run": "cargo fmt --quiet" }],
//!   "stop":     [{ "run": "msg * PUNI finished" }]
//! }
//! ```
//!
//! A hook gets JSON on stdin (`event`, `tool`, `args`, `cwd`, `session`, and
//! `result`/`ok` after a call or `final_text` at the end) and the variables
//! `PUNI_HOOK_EVENT` / `PUNI_HOOK_TOOL`. It answers with exit code 0 and
//! optionally JSON `{"decision": "allow"|"deny", "reason": "…", "context": "…"}`
//! (plain stdout counts as context), or exit code 2 to deny with stderr as the
//! reason. Other exit codes, timeouts and crashes are reported, not blocking.
//! `PUNI_NO_HOOKS=1` turns them all off.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Hook {
    /// Tool names separated by `|`; `*` is a wildcard; empty matches every tool.
    #[serde(rename = "match")]
    pub matcher: String,
    /// The command, run by PowerShell in the working folder.
    pub run: String,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct HooksConfig {
    pub pre_tool: Vec<Hook>,
    pub post_tool: Vec<Hook>,
    pub stop: Vec<Hook>,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        self.pre_tool.is_empty() && self.post_tool.is_empty() && self.stop.is_empty()
    }
}

fn disabled() -> bool {
    std::env::var("PUNI_NO_HOOKS").is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

fn glob_match(pattern: &str, name: &str) -> bool {
    let p = pattern.trim();
    if !p.contains('*') {
        return p == name;
    }
    let parts: Vec<&str> = p.split('*').collect();
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

pub fn matches(hook: &Hook, tool: &str) -> bool {
    let m = hook.matcher.trim();
    m.is_empty() || m.split('|').any(|alt| glob_match(alt, tool))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// No opinion (the call goes ahead).
    None,
    Allow,
    Deny(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct HookOutcome {
    pub decision: Decision,
    pub context: String,
    /// The hook itself failed (bad exit code, timeout); reported, not blocking.
    pub error: Option<String>,
}

/// Reads a hook's answer.
pub fn interpret(code: Option<i32>, stdout: &str, stderr: &str) -> HookOutcome {
    let clip = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    match code {
        Some(0) => {
            let out = stdout.trim();
            if let Ok(v) = serde_json::from_str::<Value>(out) {
                if v.is_object() {
                    let reason = clip(v.get("reason").and_then(Value::as_str).unwrap_or(""), 1000);
                    let decision = match v.get("decision").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().as_str() {
                        "allow" | "approve" => Decision::Allow,
                        "deny" | "block" => Decision::Deny(if reason.is_empty() { "denied".into() } else { reason }),
                        _ => Decision::None,
                    };
                    let context = clip(v.get("context").or_else(|| v.get("additional_context")).and_then(Value::as_str).unwrap_or(""), 4000);
                    return HookOutcome { decision, context, error: None };
                }
            }
            HookOutcome { decision: Decision::None, context: clip(out, 4000), error: None }
        }
        Some(2) => {
            let why = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
            HookOutcome { decision: Decision::Deny(clip(if why.is_empty() { "denied" } else { why }, 1000)), context: String::new(), error: None }
        }
        other => HookOutcome {
            decision: Decision::None,
            context: String::new(),
            error: Some(match other {
                Some(c) => format!("exited with {c}: {}", clip(stderr.trim(), 300)),
                None => "did not finish".into(),
            }),
        },
    }
}

/// Runs one hook with `input` on stdin.
pub async fn run_hook(hook: &Hook, event: &str, tool: &str, cwd: &str, input: &Value) -> HookOutcome {
    let secs = hook.timeout_secs.unwrap_or(30).clamp(1, 600);
    let mut cmd = tokio::process::Command::new("powershell.exe");
    crate::proc::hide(&mut cmd)
        .args(["-NoProfile", "-NonInteractive", "-Command", &hook.run])
        .current_dir(cwd)
        .env("PUNI_HOOK_EVENT", event)
        .env("PUNI_HOOK_TOOL", tool)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match crate::proc::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => return HookOutcome { decision: Decision::None, context: String::new(), error: Some(format!("could not start: {e}")) },
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.to_string().as_bytes()).await;
    }
    match tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output()).await {
        Ok(Ok(out)) => interpret(out.status.code(), &String::from_utf8_lossy(&out.stdout), &String::from_utf8_lossy(&out.stderr)),
        Ok(Err(e)) => HookOutcome { decision: Decision::None, context: String::new(), error: Some(e.to_string()) },
        Err(_) => HookOutcome { decision: Decision::None, context: String::new(), error: Some(format!("timed out after {secs} s")) },
    }
}

/// Before a tool call: the first deny wins. Returns `Err(reason)` to block.
pub async fn before_tool(cfg: &HooksConfig, tool: &str, args: &Value, cwd: &str, session: &str) -> Result<(), String> {
    if disabled() {
        return Ok(());
    }
    let input = json!({ "event": "pre_tool", "tool": tool, "args": args, "cwd": cwd, "session": session, "app": "PUNI" });
    for hook in cfg.pre_tool.iter().filter(|h| matches(h, tool)) {
        if let Decision::Deny(reason) = run_hook(hook, "pre_tool", tool, cwd, &input).await.decision {
            return Err(format!("Error: blocked by hook `{}`: {reason}", hook.run));
        }
    }
    Ok(())
}

/// After a tool call: notes to append to its result.
pub async fn after_tool(cfg: &HooksConfig, tool: &str, args: &Value, result: &str, ok: bool, cwd: &str, session: &str) -> String {
    if disabled() {
        return String::new();
    }
    let clipped: String = result.chars().take(32_000).collect();
    let input = json!({ "event": "post_tool", "tool": tool, "args": args, "result": clipped, "ok": ok, "cwd": cwd, "session": session, "app": "PUNI" });
    let mut notes = Vec::new();
    for hook in cfg.post_tool.iter().filter(|h| matches(h, tool)) {
        let out = run_hook(hook, "post_tool", tool, cwd, &input).await;
        match (&out.decision, out.error) {
            (Decision::Deny(reason), _) => notes.push(format!("[hook `{}` flagged this result]\n{reason}", hook.run)),
            (_, Some(e)) => notes.push(format!("[hook `{}` failed: {e}]", hook.run)),
            _ if !out.context.trim().is_empty() => notes.push(format!("[hook `{}`]\n{}", hook.run, out.context.trim())),
            _ => {}
        }
    }
    notes.join("\n\n")
}

/// At the end of a turn (in the background; output is not used).
pub fn on_stop(cfg: &HooksConfig, cwd: &str, session: &str, outcome: &str, final_text: &str) {
    if disabled() || cfg.stop.is_empty() {
        return;
    }
    let hooks = cfg.stop.clone();
    let text: String = final_text.chars().take(16_000).collect();
    let input = json!({ "event": "stop", "cwd": cwd, "session": session, "outcome": outcome, "final_text": text, "app": "PUNI" });
    let cwd = cwd.to_string();
    tokio::spawn(async move {
        for h in &hooks {
            let _ = run_hook(h, "stop", "", &cwd, &input).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_and_answers() {
        let h = |m: &str| Hook { matcher: m.into(), run: "x".into(), timeout_secs: None };
        assert!(matches(&h(""), "exec") && matches(&h("exec|write_file"), "write_file") && !matches(&h("exec"), "exec_session"));
        assert!(matches(&h("mcp_*"), "mcp_github_search") && matches(&h("*_file"), "edit_file") && !matches(&h("mcp_*"), "git"));
        assert_eq!(interpret(Some(0), r#"{"decision":"deny","reason":"no rm"}"#, "").decision, Decision::Deny("no rm".into()));
        assert_eq!(interpret(Some(0), "looks fine", "").context, "looks fine");
        assert_eq!(interpret(Some(2), "", "not allowed").decision, Decision::Deny("not allowed".into()));
        let failed = interpret(Some(1), "", "boom");
        assert_eq!(failed.decision, Decision::None);
        assert!(failed.error.unwrap().contains("boom"));
        let cfg: HooksConfig = serde_json::from_value(json!({ "preTool": [{ "match": "exec", "run": "a", "timeoutSecs": 5 }] })).unwrap();
        assert_eq!(cfg.pre_tool[0].timeout_secs, Some(5));
    }

    #[tokio::test]
    async fn a_pre_tool_hook_can_block() {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let cfg = HooksConfig {
            pre_tool: vec![Hook { matcher: "exec".into(), run: "$i = [Console]::In.ReadToEnd() | ConvertFrom-Json; if ($i.args.command -like '*rm*') { [Console]::Error.Write('no deletes'); exit 2 }".into(), timeout_secs: Some(60) }],
            ..Default::default()
        };
        let blocked = before_tool(&cfg, "exec", &json!({ "command": "rm -rf x" }), &cwd, "s").await;
        assert!(blocked.unwrap_err().contains("no deletes"));
        assert!(before_tool(&cfg, "exec", &json!({ "command": "ls" }), &cwd, "s").await.is_ok());
        assert!(before_tool(&cfg, "read_file", &json!({ "path": "rm.txt" }), &cwd, "s").await.is_ok());
    }
}
