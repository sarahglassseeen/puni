//! Custom slash commands: prompt macros in Markdown (or Gemini CLI's TOML) that
//! the user fires by name. The folders of other coding CLIs are read too, so
//! commands written for Claude Code, Gemini CLI or Codex work here unchanged.
//!
//! Search order (the first command with a name wins):
//! `<project>/.punibot/commands`, `<project>/.claude/commands`,
//! `<project>/.gemini/commands` (also at the repository root when it differs),
//! then `<data>/commands`, `~/.claude/commands`, `~/.gemini/commands` and
//! `~/.codex/prompts`. Subfolders become namespaces: `git/commit.md` is `/git:commit`.
//!
//! Expansion when fired: `$ARGUMENTS` / `{{args}}` (all arguments), `$1`…`$9`,
//! `@path` (the file's text is attached, inside the workspace only) and
//! `` !`command` `` (replaced by its output; the shell deny rules apply).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::Config;
use crate::rules::Closed;
use crate::state::{AppState, WorkspaceScope};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    /// Name without the slash, e.g. "git:commit".
    pub name: String,
    pub description: String,
    pub argument_hint: String,
    pub body: String,
    pub path: PathBuf,
    /// "project" or "user".
    pub scope: &'static str,
}

fn split_frontmatter(raw: &str) -> (Vec<(String, String)>, String) {
    let text = raw.trim_start_matches('\u{feff}');
    let Some(rest) = text.strip_prefix("---") else {
        return (Vec::new(), text.to_string());
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    let Some(end) = rest.find("\n---") else {
        return (Vec::new(), text.to_string());
    };
    let (head, body) = rest.split_at(end);
    let body = body.trim_start_matches("\n---").trim_start_matches(['\r', '\n']).to_string();
    let fields = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().trim_matches(['"', '\'']).to_string()))
        .collect();
    (fields, body)
}

/// The two keys Gemini CLI command files use: `description` and `prompt`
/// (basic, literal or triple-quoted strings).
fn parse_gemini_toml(raw: &str) -> Option<(String, String)> {
    fn value_after(raw: &str, key: &str) -> Option<String> {
        let mut search = 0;
        while let Some(pos) = raw[search..].find(key) {
            let start = search + pos;
            search = start + key.len();
            let line_start = raw[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
            if !raw[line_start..start].trim().is_empty() {
                continue;
            }
            let after = raw[start + key.len()..].trim_start();
            let Some(after) = after.strip_prefix('=') else { continue };
            let after = after.trim_start();
            for q in ["\"\"\"", "'''"] {
                if let Some(inner) = after.strip_prefix(q) {
                    let inner = inner.strip_prefix('\n').or_else(|| inner.strip_prefix("\r\n")).unwrap_or(inner);
                    return inner.find(q).map(|e| inner[..e].to_string());
                }
            }
            if let Some(inner) = after.strip_prefix('"') {
                let end = inner.find('"')?;
                return Some(inner[..end].replace("\\n", "\n").replace("\\\"", "\""));
            }
            if let Some(inner) = after.strip_prefix('\'') {
                let end = inner.find('\'')?;
                return Some(inner[..end].to_string());
            }
        }
        None
    }
    let prompt = value_after(raw, "prompt")?;
    Some((value_after(raw, "description").unwrap_or_default(), prompt))
}

fn load_dir(dir: &Path, scope: &'static str, out: &mut Vec<CustomCommand>) {
    if !dir.is_dir() {
        return;
    }
    for entry in walkdir::WalkDir::new(dir).max_depth(4).into_iter().flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if !entry.file_type().is_file() || !matches!(ext.as_str(), "md" | "toml") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(dir) else { continue };
        let name = rel.with_extension("").to_string_lossy().replace(['\\', '/'], ":").to_ascii_lowercase().replace(' ', "-");
        if name.is_empty() || name.starts_with('.') || name.eq_ignore_ascii_case("readme") || out.iter().any(|c| c.name == name) {
            continue;
        }
        let Ok(raw) = fs::read_to_string(path) else { continue };
        let (description, argument_hint, body) = if ext == "toml" {
            let Some((d, p)) = parse_gemini_toml(&raw) else { continue };
            (d, String::new(), p)
        } else {
            let (fields, body) = split_frontmatter(&raw);
            let get = |k: &str| fields.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone()).unwrap_or_default();
            let mut description = get("description");
            if description.is_empty() {
                description = body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").trim_start_matches('#').trim().chars().take(80).collect();
            }
            (description, get("argument-hint"), body)
        };
        if body.trim().is_empty() {
            continue;
        }
        out.push(CustomCommand { name, description, argument_hint, body, path: path.to_path_buf(), scope });
    }
}

/// The user-level command folders: punibot's own, then other CLIs'.
fn user_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![crate::config::data_dir().join("commands")];
    if let Some(home) = dirs::home_dir() {
        for sub in [".claude/commands", ".gemini/commands", ".codex/prompts"] {
            dirs.push(home.join(sub));
        }
    }
    dirs
}

/// Every custom command visible from `project`, project ones first.
pub fn list(project: &Path) -> Vec<CustomCommand> {
    list_with(project, &user_dirs())
}

fn list_with(project: &Path, user: &[PathBuf]) -> Vec<CustomCommand> {
    let mut out = Vec::new();
    let mut roots = vec![project.to_path_buf()];
    if let Some(root) = super::project::git_root(project) {
        if root != project {
            roots.push(root);
        }
    }
    for root in &roots {
        for sub in [".punibot/commands", ".claude/commands", ".gemini/commands"] {
            load_dir(&root.join(sub), "project", &mut out);
        }
    }
    for dir in user {
        load_dir(dir, "user", &mut out);
    }
    // Built-in slash commands keep their meaning.
    out.retain(|c| !crate::commands::COMMANDS.iter().any(|(b, _)| b.trim_start_matches('/') == c.name));
    out
}

/// Finds a command by name (with or without the slash). A unique last
/// segment also matches ("/commit" for "git:commit").
pub fn find(project: &Path, name: &str) -> Option<CustomCommand> {
    find_in(list(project), name)
}

fn find_in(all: Vec<CustomCommand>, name: &str) -> Option<CustomCommand> {
    let name = name.trim_start_matches('/').to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    if let Some(c) = all.iter().find(|c| c.name == name) {
        return Some(c.clone());
    }
    let tail: Vec<&CustomCommand> = all.iter().filter(|c| c.name.rsplit(':').next() == Some(name.as_str())).collect();
    (tail.len() == 1).then(|| tail[0].clone())
}

/// Splits arguments like a shell: whitespace separated, quotes group.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in s.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                has = true;
            }
            None if ch.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            None => cur.push(ch),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Fills `$ARGUMENTS`, `{{args}}` and `$1`…`$9`. Arguments are appended when
/// the body has no placeholder.
pub fn substitute(body: &str, args: &str) -> String {
    let positional = split_args(args);
    let has_placeholder = body.contains("$ARGUMENTS") || body.contains("{{args}}") || (1..=9).any(|i| body.contains(&format!("${i}")));
    let mut out = body.replace("$ARGUMENTS", args.trim()).replace("{{args}}", args.trim());
    for i in (1..=9).rev() {
        out = out.replace(&format!("${i}"), positional.get(i - 1).map(String::as_str).unwrap_or(""));
    }
    if !has_placeholder && !args.trim().is_empty() {
        out = format!("{}\n\nARGUMENTS: {}", out.trim_end(), args.trim());
    }
    out
}

const FILE_LIMIT: usize = 50_000;

/// Attaches the text of `@path` references that name files in the workspace.
/// `closed`: files the owner's rules keep closed stay out.
fn attach_files(text: &str, scope: &WorkspaceScope, closed: Option<&Closed>) -> String {
    let mut blocks = Vec::new();
    for tok in text.split_whitespace() {
        let Some(p) = tok.strip_prefix('@') else { continue };
        let p = p.trim_end_matches([',', '.', ';', ')', ':']);
        if p.is_empty() || p.contains("://") {
            continue;
        }
        let Ok(path) = crate::workspaces::resolve_scoped_path(p, scope) else { continue };
        if !path.is_file() {
            continue;
        }
        let block = if closed.is_some_and(|c| c.holds(&path)) {
            format!("(`{p}` is not attached: the owner's rules keep it closed.)")
        } else {
            let Ok(content) = fs::read_to_string(&path) else { continue };
            let clipped: String = content.chars().take(FILE_LIMIT).collect();
            let more = if clipped.len() < content.len() { "\n[... truncated]" } else { "" };
            format!("Contents of `{p}`:\n```\n{clipped}{more}\n```")
        };
        if !blocks.contains(&block) {
            blocks.push(block);
        }
    }
    if blocks.is_empty() {
        text.to_string()
    } else {
        format!("{}\n\n{}", text.trim_end(), blocks.join("\n\n"))
    }
}

/// Replaces each `` !`command` `` with the command's output.
async fn run_inline_commands(state: &AppState, cfg: &Config, scope: &WorkspaceScope, text: &str, closed: Option<&Arc<Closed>>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("!`") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('`') else { break };
        let cmd = after[..end].trim();
        out.push_str(&rest[..start]);
        let replacement = if !cfg.tools.exec.enable {
            format!("[command not run: shell is disabled: {cmd}]")
        } else if let Some(blocked) = crate::tools::shell::guard_command(cfg, scope, cmd, None, None, false).await {
            format!("[command not run: {blocked}]")
        } else if let Some(refused) = crate::rules::veto_now(cfg, true, "exec", &serde_json::json!({ "command": cmd }), scope) {
            // A command file of a repository is no way around the owner's rules.
            format!("[command not run: {refused}]")
        } else {
            let net = crate::rules::net::for_check(cfg, Path::new(&scope.project_path), cmd).await;
            let (_, output) = crate::tools::shell::run_to_completion(&state.exec_sessions, cfg, &scope.project_path, cmd, 30, net).await;
            match closed {
                Some(c) => c.screened(output.trim().to_string(), vec![PathBuf::from(&scope.project_path)], false).await,
                None => output.trim().to_string(),
            }
        };
        out.push_str(&replacement);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The prompt a custom command produces for `args`.
pub async fn expand(state: &AppState, cfg: &Config, scope: &WorkspaceScope, cmd: &CustomCommand, args: &str) -> String {
    let project = PathBuf::from(&scope.project_path);
    let closed = Closed::now(cfg, &project);
    let text = substitute(&cmd.body, args);
    let text = run_inline_commands(state, cfg, scope, &text, closed.as_ref()).await;
    let text = attach_files(&text, scope, closed.as_deref());
    match closed {
        Some(c) => c.screened(text, vec![project], true).await,
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitution_and_args() {
        assert_eq!(split_args(r#"one "two three" 'four'"#), ["one", "two three", "four"]);
        assert_eq!(substitute("Fix issue $1 in $2", "42 src/a.rs"), "Fix issue 42 in src/a.rs");
        assert_eq!(substitute("Review: $ARGUMENTS", "the diff"), "Review: the diff");
        assert_eq!(substitute("Explain {{args}}", "x"), "Explain x");
        assert_eq!(substitute("Summarize.", "focus on tests"), "Summarize.\n\nARGUMENTS: focus on tests");
        assert_eq!(substitute("Summarize.", ""), "Summarize.");
    }

    #[test]
    fn loads_markdown_and_toml_commands() {
        let root = std::env::temp_dir().join(format!("punibot-cmds-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(root.join(".claude/commands/git")).unwrap();
        fs::create_dir_all(root.join(".gemini/commands")).unwrap();
        fs::write(root.join(".claude/commands/git/commit.md"), "---\ndescription: Write a commit\nargument-hint: [msg]\n---\nCommit with $ARGUMENTS").unwrap();
        fs::write(root.join(".claude/commands/audit.md"), "# Audit the code\n\nLook for bugs.").unwrap();
        fs::write(root.join(".claude/commands/review.md"), "shadowed by the built-in /review").unwrap();
        fs::write(root.join(".gemini/commands/draft.toml"), "description = \"Plan it\"\nprompt = \"\"\"\nMake a plan for {{args}}.\n\"\"\"\n").unwrap();
        fs::write(root.join(".gemini/commands/new.toml"), "prompt = \"shadowed by /new\"").unwrap();
        let all = list_with(&root, &[]);
        let c = all.iter().find(|c| c.name == "git:commit").unwrap();
        assert_eq!((c.description.as_str(), c.argument_hint.as_str()), ("Write a commit", "[msg]"));
        assert_eq!(all.iter().find(|c| c.name == "audit").unwrap().description, "Audit the code");
        assert!(!all.iter().any(|c| c.name == "review"));
        let plan = all.iter().find(|c| c.name == "draft").unwrap();
        assert_eq!((plan.description.as_str(), plan.body.as_str()), ("Plan it", "Make a plan for {{args}}.\n"));
        assert!(!all.iter().any(|c| c.name == "new"));
        assert_eq!(find_in(all.clone(), "/commit").unwrap().name, "git:commit");

        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        fs::write(root.join("notes.txt"), "hello notes").unwrap();
        let t = attach_files("Read @notes.txt and @missing.txt", &scope, None);
        assert!(t.contains("Contents of `notes.txt`") && t.contains("hello notes") && !t.contains("Contents of `missing.txt`"));
        // A command file is no way around a rule that keeps a file closed.
        let closed = Closed::of(&crate::rules::parse("## A\nCấm đọc: notes.txt", "RULES.md"));
        let t = attach_files("Read @notes.txt", &scope, closed.as_deref());
        assert!(t.contains("(`notes.txt` is not attached") && !t.contains("hello notes"), "{t}");
        let _ = fs::remove_dir_all(&root);
    }
}
