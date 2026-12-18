//! `git`: read-only Git inspection with a fixed set of actions. Runs git with
//! an argument list (no shell), so it works when shell execution is off and
//! cannot change the repository.

use serde_json::{json, Value};
use std::time::Duration;

use crate::state::WorkspaceScope;

const MAX_OUTPUT: usize = 40_000;

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "git",
        "description": "Inspect the Git repository of the working directory (read-only). Actions: status (branch + changed files), diff (unstaged; staged=true for the index; rev for a commit range like 'main...HEAD'), log (recent commits, optionally for a path), show (one commit or 'rev:path' file content), blame (who changed lines of a file), branches, worktrees, reflog, stashes, remotes. To commit, push or switch branches use the shell, and only when the user asked.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["status", "diff", "log", "show", "blame", "branches", "worktrees", "reflog", "stashes", "remotes"] },
                "path": { "type": "string", "description": "File or folder to limit diff/log/blame to." },
                "rev": { "type": "string", "description": "Commit, range or 'rev:path' for show/diff/log." },
                "staged": { "type": "boolean", "description": "diff: compare the index with HEAD." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "log: number of commits (default 20)." },
                "start_line": { "type": "integer", "minimum": 1, "description": "blame: first line." },
                "end_line": { "type": "integer", "minimum": 1, "description": "blame: last line." },
                "stat": { "type": "boolean", "description": "diff/show: only the per-file summary." }
            },
            "required": ["action"]
        }
    }})
}

fn safe_ref(s: &str) -> Result<&str, String> {
    let s = s.trim();
    if s.is_empty() || s.starts_with('-') || s.chars().any(|c| c.is_control()) {
        return Err(format!("invalid revision '{s}'"));
    }
    Ok(s)
}

fn safe_path(s: &str) -> Result<&str, String> {
    let s = s.trim();
    if s.starts_with('-') || s.chars().any(|c| c.is_control()) {
        return Err(format!("invalid path '{s}'"));
    }
    Ok(s)
}

/// The git arguments for one call.
pub fn build_args(args: &Value) -> Result<Vec<String>, String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    let b = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
    let action = s("action").unwrap_or("status");
    let mut a: Vec<String> = ["--no-pager", "--literal-pathspecs", "-c", "core.quotepath=false", "-c", "color.ui=false", "-c", "core.fsmonitor=false", "-c", "gc.auto=0", "-c", "credential.helper="]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let push = |a: &mut Vec<String>, xs: &[&str]| a.extend(xs.iter().map(|x| x.to_string()));
    match action {
        "status" => push(&mut a, &["status", "--short", "--branch", "--untracked-files=normal"]),
        "diff" => {
            push(&mut a, &["diff", "--no-ext-diff"]);
            if b("staged") {
                a.push("--cached".into());
            }
            if b("stat") {
                a.push("--stat".into());
            }
            if let Some(r) = s("rev") {
                a.push(safe_ref(r)?.into());
            }
            if let Some(p) = s("path") {
                push(&mut a, &["--", safe_path(p)?]);
            }
        }
        "log" => {
            let n = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 200);
            push(&mut a, &["log", &format!("-n{n}"), "--date=short", "--pretty=format:%h %ad %an%d %s"]);
            if let Some(r) = s("rev") {
                a.push(safe_ref(r)?.into());
            }
            if let Some(p) = s("path") {
                push(&mut a, &["--follow", "--", safe_path(p)?]);
            }
        }
        "show" => {
            let r = safe_ref(s("rev").unwrap_or("HEAD"))?;
            push(&mut a, &["show", "--no-ext-diff"]);
            if b("stat") {
                a.push("--stat".into());
            }
            a.push(r.into());
        }
        "blame" => {
            let p = safe_path(s("path").ok_or("blame needs 'path'")?)?;
            a.push("blame".into());
            a.push("--date=short".into());
            let start = args.get("start_line").and_then(Value::as_u64);
            let end = args.get("end_line").and_then(Value::as_u64);
            if let Some(st) = start {
                a.push(format!("-L{st},{}", end.unwrap_or(st + 40).max(st)));
            }
            if let Some(r) = s("rev") {
                a.push(safe_ref(r)?.into());
            }
            push(&mut a, &["--", p]);
        }
        "branches" => push(&mut a, &["branch", "-a", "-vv", "--sort=-committerdate"]),
        "worktrees" => push(&mut a, &["worktree", "list"]),
        "reflog" => {
            let n = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 200);
            push(&mut a, &["reflog", "show", &format!("-n{n}")]);
            if let Some(r) = s("rev") {
                a.push(safe_ref(r)?.into());
            }
        }
        "stashes" => push(&mut a, &["stash", "list"]),
        "remotes" => push(&mut a, &["remote", "-v"]),
        other => return Err(format!("unknown action '{other}'")),
    }
    Ok(a)
}

pub async fn run(scope: &WorkspaceScope, args: &Value) -> Result<String, String> {
    let argv = build_args(args)?;
    let cwd = std::path::PathBuf::from(&scope.project_path);
    if super::project::git_root(&cwd).is_none() {
        return Err(format!("{} is not inside a Git repository", scope.project_path));
    }
    let mut cmd = tokio::process::Command::new("git");
    crate::proc::hide(&mut cmd).args(&argv).current_dir(&cwd).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .map_err(|_| "git timed out after 30 s".to_string())?
        .map_err(|e| format!("could not run git: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    let errtext = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(if errtext.is_empty() { format!("git exited with {}", out.status) } else { errtext });
    }
    if text.chars().count() > MAX_OUTPUT {
        text = text.chars().take(MAX_OUTPUT).collect::<String>() + "\n[... output truncated; narrow it with path, rev or stat]";
    }
    if text.trim().is_empty() {
        text = match args.get("action").and_then(Value::as_str).unwrap_or("status") {
            "diff" => "No differences.".into(),
            _ => "(no output)".into(),
        };
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_fixed_argument_lists() {
        let a = build_args(&json!({ "action": "diff", "staged": true, "path": "src/a.rs" })).unwrap();
        assert_eq!(&a[12..], ["diff", "--no-ext-diff", "--cached", "--", "src/a.rs"]);
        let a = build_args(&json!({ "action": "log", "limit": 5 })).unwrap();
        assert!(a.contains(&"-n5".to_string()));
        assert!(build_args(&json!({ "action": "show", "rev": "--output=x" })).is_err());
        assert!(build_args(&json!({ "action": "push" })).is_err());
        assert!(build_args(&json!({ "action": "blame" })).is_err());
        let a = build_args(&json!({ "action": "blame", "path": "x.rs", "start_line": 10 })).unwrap();
        assert!(a.contains(&"-L10,50".to_string()));
    }
}
