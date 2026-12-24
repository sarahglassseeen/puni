//! `git`: read-only Git inspection with a fixed set of actions. Runs git with
//! an argument list (no shell), so it works when shell execution is off and
//! cannot change the repository. The repository is the one `path` lies in,
//! else the chat's own, else the only one right below the chat's folder.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::rules::Closed;
use crate::state::WorkspaceScope;

const MAX_OUTPUT: usize = 40_000;

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "git",
        "description": "Look into a Git repository (changes nothing): status, diff (unstaged; staged=true for the index; rev for a range like 'main...HEAD'), log, show (a commit, or 'rev:path' for a file as it was), blame, branches, worktrees, reflog, stashes, remotes. To commit, push or switch branches use the shell, and only when the user asked.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["status", "diff", "log", "show", "blame", "branches", "worktrees", "reflog", "stashes", "remotes"] },
                "path": { "type": "string", "description": "File or folder, relative to the working folder, or absolute; also in another repository. diff, log and blame are limited to it" },
                "rev": { "type": "string", "description": "Commit, range, or 'rev:path'" },
                "staged": { "type": "boolean", "description": "diff: the index against HEAD" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "log: commits (default 20)" },
                "start_line": { "type": "integer", "minimum": 1, "description": "blame: first line" },
                "end_line": { "type": "integer", "minimum": 1, "description": "blame: last line" },
                "stat": { "type": "boolean", "description": "diff, show: only the summary per file" }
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

const ACTIONS: &str = "status, diff, log, show, blame, branches, worktrees, reflog, stashes, remotes";

/// "diff --stat", "git diff --staged": an action written as on a command line,
/// as the arguments it stands for.
fn one_word(args: &Value) -> Result<Value, String> {
    let mut out = args.clone();
    let mut words = args.get("action").and_then(Value::as_str).unwrap_or("").split_whitespace().skip_while(|w| *w == "git");
    out["action"] = json!(words.next().unwrap_or("status"));
    for w in words {
        let k = match w {
            "--stat" => "stat",
            "--staged" | "--cached" => "staged",
            _ => return Err(format!("'{w}' does not belong into action, which is one word ({ACTIONS}): path, rev, staged, stat and limit are arguments of their own")),
        };
        out[k] = json!(true);
    }
    Ok(out)
}

/// Why a diff is empty, when it is not because nothing has changed.
async fn why_empty(root: &Path, cwd: &Path, path: Option<&str>, args: &Value) -> Option<Result<String, String>> {
    let git = |a: &[&str]| {
        let mut cmd = tokio::process::Command::new("git");
        crate::proc::hide(&mut cmd).arg("--literal-pathspecs").args(a).current_dir(cwd).env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
        async move { tokio::time::timeout(Duration::from_secs(10), crate::proc::output(&mut cmd, None)).await.ok()?.ok() }
    };
    if let Some(p) = path {
        // (`path` is seen from the root then, which is where git runs.)
        let known = git(&["ls-files", "--cached", "--", p]).await?;
        if known.status.success() && known.stdout.is_empty() {
            let there = root.join(p).exists();
            let gone = || async { git(&["log", "-n1", "--format=%h", "--all", "--", p]).await.is_some_and(|o| !o.stdout.is_empty()) };
            if there {
                return Some(Ok(format!("No differences: {p} is not tracked by Git yet, so there is nothing to compare it with. read_file shows what is in it.")));
            }
            if !gone().await {
                return Some(Err(format!("{p} is neither on disk nor known to this repository: look for it with find_files")));
            }
        }
    }
    let plain = args.get("rev").and_then(Value::as_str).is_none_or(|r| r.trim().is_empty()) && args.get("staged").and_then(Value::as_bool) != Some(true);
    if plain {
        let mut a = vec!["diff", "--cached", "--quiet"];
        a.extend(path.iter().flat_map(|p| ["--", *p]));
        if git(&a).await?.status.code() == Some(1) {
            return Some(Ok("No unstaged differences. Staged ones are there: see them with staged=true.".into()));
        }
    }
    None
}

/// The git arguments for one call. `without`: pathspecs of files that are left
/// out of what `diff` and `show` print.
pub fn build_args(args: &Value, without: &[String]) -> Result<Vec<String>, String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    let b = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
    let action = s("action").unwrap_or("status");
    // (Paths are meant as they stand, unless some have to be left out.)
    let literal = |p: &str| if without.is_empty() { p.to_string() } else { format!(":(literal){p}") };
    let mut a: Vec<String> = ["--no-pager", if without.is_empty() { "--literal-pathspecs" } else { "--no-literal-pathspecs" }, "-c", "core.quotepath=false", "-c", "color.ui=false", "-c", "core.fsmonitor=false", "-c", "gc.auto=0", "-c", "credential.helper="]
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
                push(&mut a, &["--", &literal(safe_path(p)?)]);
            } else if !without.is_empty() {
                a.push("--".into());
            }
            a.extend(without.iter().cloned());
        }
        "log" => {
            let n = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 200);
            push(&mut a, &["log", &format!("-n{n}"), "--date=short", "--pretty=format:%h %ad %an%d %s"]);
            if let Some(r) = s("rev") {
                a.push(safe_ref(r)?.into());
            }
            if let Some(p) = s("path") {
                push(&mut a, &["--follow", "--", &literal(safe_path(p)?)]);
            }
        }
        "show" => {
            let r = safe_ref(s("rev").unwrap_or("HEAD"))?;
            push(&mut a, &["show", "--no-ext-diff"]);
            if b("stat") {
                a.push("--stat".into());
            }
            a.push(r.into());
            // `rev:path` is one file, not a commit.
            if !without.is_empty() && !r.contains(':') {
                a.push("--".into());
                a.extend(without.iter().cloned());
            }
        }
        "blame" => {
            let p = safe_path(s("path").ok_or("blame needs 'path'")?)?;
            a.push("blame".into());
            a.push("--date=short".into());
            let start = args.get("start_line").and_then(Value::as_u64);
            let end = args.get("end_line").and_then(Value::as_u64);
            if let Some(st) = start {
                a.push(format!("-L{st},{}", end.unwrap_or(st.saturating_add(40)).max(st)));
            }
            if let Some(r) = s("rev") {
                a.push(safe_ref(r)?.into());
            }
            push(&mut a, &["--", &literal(p)]);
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
        other => return Err(format!("unknown action '{other}'; there are {ACTIONS}. What changes something is run with exec")),
    }
    Ok(a)
}

/// Where git runs, `path` as seen from there (`None` for the whole
/// repository), and whether that is another repository than the chat's own.
struct Place {
    cwd: PathBuf,
    path: Option<String>,
    elsewhere: bool,
}

fn place(scope: &WorkspaceScope, path: Option<&str>) -> Result<Place, String> {
    let project = PathBuf::from(&scope.project_path);
    let own = super::project::git_root(&project);
    if let Some(raw) = path {
        // (The file may be gone: its folders still say where it was.)
        let full = PathBuf::from(crate::workspaces::clean_win_path(&crate::workspaces::resolve_scoped_path(raw, scope).map_err(|(_, m)| m)?));
        let Some(root) = super::project::git_root(&full) else { return Err(no_repository(&project, &format!("{raw} is not in a Git repository"))) };
        let same = |a: &Path, b: &Path| crate::workspaces::path_is_within(a, b) && crate::workspaces::path_is_within(b, a);
        let inside = full.strip_prefix(&root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
        let elsewhere = !own.is_some_and(|o| same(&fs_canonical(&o), &fs_canonical(&root)));
        return Ok(Place { cwd: root, path: Some(inside).filter(|p| !p.is_empty()), elsewhere });
    }
    if own.is_some() {
        return Ok(Place { cwd: project, path: None, elsewhere: false });
    }
    match &super::project::child_repos(&project)[..] {
        [one] => Ok(Place { cwd: one.clone(), path: None, elsewhere: true }),
        _ => Err(no_repository(&project, &format!("{} is not in a Git repository", scope.project_path))),
    }
}

fn fs_canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// What is wrong, and the repositories there are.
fn no_repository(project: &Path, why: &str) -> String {
    let names: Vec<String> = super::project::child_repos(project).iter().take(12).filter_map(|r| Some(r.file_name()?.to_string_lossy().to_string())).collect();
    match names.first() {
        Some(first) => format!("{why}. Repositories below the working folder: {}. Give one in path, e.g. path=\"{first}\".", names.join(", ")),
        None => format!("{why}, and none lies right below the working folder. Give a file or folder of the repository in path."),
    }
}

/// How many files that are left out the call would have shown.
async fn left_out(cwd: &Path, args: &Value, only: &[String]) -> usize {
    let mut call = args.clone();
    // Their names, and nothing of what is in them.
    call["stat"] = json!(false);
    call["path"] = Value::Null;
    let Ok(mut argv) = build_args(&call, only) else { return 0 };
    let Some(at) = argv.iter().position(|a| a == "--no-ext-diff") else { return 0 };
    argv.splice(at + 1..at + 1, ["--name-only", "-z", "--format="].map(String::from));
    if args.get("action").and_then(Value::as_str) == Some("diff") {
        argv.retain(|a| a != "--format=");
    }
    let mut cmd = tokio::process::Command::new("git");
    crate::proc::hide(&mut cmd).args(&argv).current_dir(cwd).env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(20), crate::proc::output(&mut cmd, None)).await.ok().and_then(Result::ok);
    // (With a path only what lies there counts; it is seen from the root then.)
    let below = args.get("path").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let inside = |n: &str| below.is_empty() || n == below || n.starts_with(&format!("{below}/"));
    out.map_or(0, |o| String::from_utf8_lossy(&o.stdout).split('\0').map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty() && inside(n)).count())
}

/// `closed`: files the owner's rules keep closed; what is in them is left out.
pub async fn run(scope: &WorkspaceScope, args: &Value, closed: Option<&Closed>) -> Result<String, String> {
    let args = &one_word(args)?;
    let Place { cwd, path, elsewhere } = place(scope, args.get("path").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()))?;
    let mut call = args.clone();
    call["path"] = json!(path);
    let action = args.get("action").and_then(Value::as_str).unwrap_or("status").to_string();
    let root = super::project::git_root(&cwd).unwrap_or_else(|| cwd.clone());
    let closed = closed.filter(|_| matches!(action.as_str(), "diff" | "show"));
    let argv = build_args(&call, &closed.map(|c| c.pathspecs(&root, true)).unwrap_or_default())?;
    // The content of a file under its number: nobody can tell which file.
    if let Some(rev) = args.get("rev").and_then(Value::as_str).filter(|_| closed.is_some()) {
        if crate::rules::closed::is_blob(&cwd, rev.trim()) {
            return Err("that is the content of a file by its number, and the owner's rules keep some files closed: name it as rev:path".into());
        }
    }
    let mut cmd = tokio::process::Command::new("git");
    crate::proc::hide(&mut cmd).args(&argv).current_dir(&cwd).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
    let only = closed.filter(|_| !argv.last().is_some_and(|a| a.contains(':') && !a.starts_with(':'))).map(|c| c.pathspecs(&root, false)).unwrap_or_default();
    let held = async { if only.is_empty() { 0 } else { left_out(&cwd, &call, &only).await } };
    let (out, held) = tokio::join!(tokio::time::timeout(Duration::from_secs(30), crate::proc::output(&mut cmd, None)), held);
    let out = out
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
        let why = if action == "diff" && held == 0 { why_empty(&root, &cwd, call["path"].as_str(), &call).await } else { None };
        text = match why {
            Some(why) => why?,
            None if action == "diff" => "No differences.".into(),
            None => "(no output)".into(),
        };
    }
    if elsewhere {
        text = format!("Repository: {}\n{text}", cwd.display());
    }
    if held > 0 {
        text = format!("{}\n\n{}", text.trim_end(), crate::rules::closed::left_out(held));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `git` for the tests: a repository with one commit.
    fn repository(dir: &Path, file: &str) {
        let git = |args: &[&str]| {
            let mut c = std::process::Command::new("git");
            c.args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]).args(args).current_dir(dir);
            assert!(crate::proc::hide_std(&mut c).output().unwrap().status.success(), "{args:?}");
        };
        std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        std::fs::write(dir.join(file), "one\n").unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", &format!("add {file}")]);
    }

    #[tokio::test]
    async fn finds_the_repository_a_call_is_about() {
        let root = std::env::temp_dir().join(format!("punibot-git-{}", uuid::Uuid::new_v4().simple()));
        repository(&root.join("one"), "src/a.txt");
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        let ask = async |args: Value| run(&scope, &args, None).await;
        // The only one below the folder, and it says so.
        let out = ask(json!({ "action": "status" })).await.unwrap();
        assert!(out.starts_with("Repository: ") && out.contains("one") && out.contains("## main"), "{out}");
        repository(&root.join("two"), "b.txt");
        let e = ask(json!({ "action": "status" })).await.unwrap_err();
        assert!(e.contains("Repositories below the working folder: one, two") && e.contains("path=\"one\""), "{e}");
        // The one the path lies in, whichever way it is written.
        assert!(ask(json!({ "action": "log", "path": "two" })).await.unwrap().contains("add b.txt"));
        std::fs::write(root.join("one/src/a.txt"), "two\n").unwrap();
        std::fs::write(root.join("one/other.txt"), "x\n").unwrap();
        for path in ["one/src".to_string(), "one\\src\\a.txt".to_string(), root.join("one/src/a.txt").to_string_lossy().to_string()] {
            let out = ask(json!({ "action": "diff", "path": path })).await.unwrap();
            assert!(out.contains("-one") && out.contains("+two"), "{path}: {out}");
        }
        assert!(ask(json!({ "action": "blame", "path": "one/src/a.txt" })).await.unwrap().contains("two"));
        std::fs::remove_file(root.join("two/b.txt")).unwrap();
        assert!(ask(json!({ "action": "log", "path": "two/b.txt" })).await.unwrap().contains("add b.txt"), "a file that is gone");
        // Why there is nothing to see.
        let e = ask(json!({ "action": "diff", "path": "one/nofile.txt" })).await.unwrap_err();
        assert!(e.contains("nofile.txt is neither on disk nor known to this repository"), "{e}");
        let out = ask(json!({ "action": "diff", "path": "one/other.txt" })).await.unwrap();
        assert!(out.contains("other.txt is not tracked by Git yet"), "{out}");
        assert!(crate::proc::hide_std(std::process::Command::new("git").args(["add", "src/a.txt"]).current_dir(root.join("one"))).output().unwrap().status.success());
        let out = ask(json!({ "action": "diff", "path": "one/src/a.txt" })).await.unwrap();
        assert!(out.contains("see them with staged=true"), "{out}");
        assert!(ask(json!({ "action": "diff --staged", "path": "one/src/a.txt" })).await.unwrap().contains("+two"));
        assert!(ask(json!({ "action": "git diff --cached --stat", "path": "one" })).await.unwrap().contains("a.txt | 2 +-"));
        assert_eq!(ask(json!({ "action": "diff", "rev": "HEAD", "path": "two" })).await.unwrap().contains("-one"), true);
        let e = ask(json!({ "action": "commit -m x", "path": "one" })).await.unwrap_err();
        assert!(e.contains("does not belong into action"), "{e}");
        let e = ask(json!({ "action": "push", "path": "one" })).await.unwrap_err();
        assert!(e.contains("there are status, diff, log") && e.contains("exec"), "{e}");
        // In a repository of its own nothing is said about it.
        let own = WorkspaceScope::new(&root.join("one/src").to_string_lossy(), true);
        let out = run(&own, &json!({ "action": "diff", "path": "a.txt", "staged": true }), None).await.unwrap();
        assert!(out.starts_with("diff --git"), "{out}");
        assert!(run(&own, &json!({ "action": "log", "path": "../../two" }), None).await.is_err(), "outside of the chat's folder");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn builds_fixed_argument_lists() {
        let args_of = |v: Value| build_args(&v, &[]);
        let a = args_of(json!({ "action": "diff", "staged": true, "path": "src/a.rs" })).unwrap();
        assert_eq!(&a[12..], ["diff", "--no-ext-diff", "--cached", "--", "src/a.rs"]);
        let a = args_of(json!({ "action": "log", "limit": 5 })).unwrap();
        assert!(a.contains(&"-n5".to_string()));
        assert!(args_of(json!({ "action": "show", "rev": "--output=x" })).is_err());
        assert!(args_of(json!({ "action": "push" })).is_err());
        assert!(args_of(json!({ "action": "blame" })).is_err());
        let a = args_of(json!({ "action": "blame", "path": "x.rs", "start_line": 10 })).unwrap();
        assert!(a.contains(&"-L10,50".to_string()));
    }
}
