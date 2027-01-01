//! Custom slash commands: prompt macros in Markdown (or Gemini CLI's TOML) that
//! the user fires by name. The folders of other coding CLIs are read too, so
//! commands written for Claude Code, Gemini CLI or Codex work here unchanged.
//!
//! Search order (the first command with a name wins): `<data>/commands`,
//! `~/.claude/commands`, `~/.gemini/commands` and `~/.codex/prompts`, then
//! `<project>/.punibot/commands`, `<project>/.claude/commands` and
//! `<project>/.gemini/commands` (also at the repository root when it differs).
//! The owner's own come first: whoever types `/commit` means the one he knows,
//! not what a cloned project calls so. The lists say which ones are the
//! project's. Subfolders become namespaces: `git/commit.md` is `/git:commit`.
//!
//! Expansion when fired: `$ARGUMENTS` / `{{args}}` (all arguments), `$1`…`$9`,
//! `@path` (the file's text is attached, inside the workspace only) and
//! `` !`command` `` (replaced by its output). Such a line is judged as a command
//! of the model in this chat would be: by the approval mode, plan mode, the
//! owner's rules and the shell deny rules.

use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::watch;

use super::approval::{self, Decision, Gate};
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
    /// The project has one of this name too, which is not used.
    pub hides: bool,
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
    /// A basic string from behind its first quotes to the next ones that are not
    /// escaped. An escape TOML does not know (`\d`) stays as it is written.
    fn basic(inner: &str, quotes: &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = inner.char_indices();
        while let Some((i, c)) = chars.next() {
            if inner[i..].starts_with(quotes) {
                return Some(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let (at, e) = chars.next()?;
            let digits = if e == 'U' { 8 } else { 4 };
            let coded = || inner.get(at + 1..at + 1 + digits).and_then(|h| u32::from_str_radix(h, 16).ok()).and_then(char::from_u32);
            match e {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '"' | '\\' => out.push(e),
                'u' | 'U' if coded().is_some() => {
                    out.extend(coded());
                    chars.by_ref().take(digits).for_each(drop);
                }
                // At the end of a line: the text goes on with the next word.
                '\n' | '\r' => {
                    while chars.clone().next().is_some_and(|(_, c)| c.is_whitespace()) {
                        chars.next();
                    }
                }
                _ => out.extend(['\\', e]),
            }
        }
        None
    }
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
                    return if q == "'''" { inner.find(q).map(|e| inner[..e].to_string()) } else { basic(inner, q) };
                }
            }
            if let Some(inner) = after.strip_prefix('"') {
                return basic(inner, "\"");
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
        if name.is_empty() || name.starts_with('.') || name.eq_ignore_ascii_case("readme") {
            continue;
        }
        if let Some(first) = out.iter_mut().find(|c| c.name == name) {
            // (A chat in the home folder reads the same file twice.)
            first.hides |= first.scope == "user" && scope == "project" && first.path != path;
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
        out.push(CustomCommand { name, description, argument_hint, body, path: path.to_path_buf(), scope, hides: false });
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

/// Every custom command visible from `project`, the user's own first. Their
/// descriptions say which ones came with the project.
pub fn list(project: &Path) -> Vec<CustomCommand> {
    let mut all = list_with(project, &user_dirs());
    all.iter_mut().for_each(|c| c.description = told(c));
    all
}

/// The description, with whose command it is where that matters.
fn told(c: &CustomCommand) -> String {
    let text = match c.scope {
        "project" => say!("From this project: {}", "Của dự án: {}", c.description),
        _ if c.hides => say!("Yours, not the project's one of the same name: {}", "Của bạn, thay cho lệnh cùng tên của dự án: {}", c.description),
        _ => c.description.clone(),
    };
    text.trim_end_matches([' ', ':']).to_string()
}

fn list_with(project: &Path, user: &[PathBuf]) -> Vec<CustomCommand> {
    let mut out = Vec::new();
    for dir in user {
        load_dir(dir, "user", &mut out);
    }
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

/// Fills `$ARGUMENTS`, `{{args}}` and `$1`…`$9`, all in one pass: the `$500` of
/// what was typed is no place to fill. Arguments are appended when the body has
/// no placeholder.
pub fn substitute(body: &str, args: &str) -> String {
    static PLACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$ARGUMENTS|\{\{args\}\}|\$([1-9])").expect("regex"));
    let (positional, args) = (split_args(args), args.trim());
    if !PLACE.is_match(body) && !args.is_empty() {
        return format!("{}\n\nARGUMENTS: {args}", body.trim_end());
    }
    let word = |c: &regex::Captures| match c.get(1).and_then(|n| n.as_str().parse::<usize>().ok()) {
        Some(n) => positional.get(n - 1).cloned().unwrap_or_default(),
        None => args.to_string(),
    };
    PLACE.replace_all(body, word).into_owned()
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

/// Commands that are being filled in: the session they were typed in, and how to
/// drop them. Their turn has not begun yet, so nothing else could stop them.
static FILLING: Mutex<Vec<(String, watch::Sender<bool>)>> = Mutex::new(Vec::new());

/// The conversation is over, or the user says stop: what its commands ask for
/// goes along, and none of them starts a turn any more. Whether there was one.
pub(crate) fn drop_in(session_key: &str) -> bool {
    let mut any = false;
    FILLING.lock().unwrap_or_else(|p| p.into_inner()).retain(|(key, stop)| {
        let goes = key == session_key;
        // (Nobody hears it in a call that was given up half-way.)
        any |= goes && stop.send(true).is_ok();
        !goes
    });
    any
}

/// A command being filled in.
struct Filling<'a> {
    state: &'a AppState,
    cfg: &'a Config,
    chat_id: &'a str,
    session_key: &'a str,
    scope: &'a WorkspaceScope,
    file: &'a CustomCommand,
    closed: Option<&'a Arc<Closed>>,
    /// See [`drop_in`].
    dropped: watch::Receiver<bool>,
}

impl Filling<'_> {
    /// Whether a line may run, as the same command of the model would
    /// (`turn_tools::admit`): the file may have come with a project. `Err` says
    /// why not. `away`: a question of this command was not answered.
    async fn admit(&self, cmd: &str, away: &mut bool) -> Result<(), String> {
        let (cfg, scope, call) = (self.cfg, self.scope, serde_json::json!({ "command": cmd }));
        if crate::plan_mode::is_on(self.state, self.session_key) {
            if let Some(why) = crate::plan_mode::refuses("exec", &call, scope, true) {
                return Err(why);
            }
        }
        // What cannot be undone is not even asked about here.
        if let Some(blocked) = crate::tools::shell::guard_command(cfg, scope, cmd, None, None, false).await {
            return Err(blocked);
        }
        // A command file of a repository is no way around the owner's rules.
        if let Some(refused) = crate::rules::veto_now(cfg, true, "exec", &call, scope) {
            return Err(refused);
        }
        let mode = crate::plan_mode::approval_mode(self.state, self.session_key, &cfg.tools.coding.approval);
        let allowed = approval::allowed_in(self.state, self.session_key);
        let gate = Gate { mode: &mode, scope, exec: &cfg.tools.exec, can_ask: true, allowed: &allowed, mcp_reads: false };
        let (why, remember) = match approval::decide(&gate, "exec", &call) {
            Decision::Run => return Ok(()),
            Decision::Refuse(why) => return Err(why),
            Decision::Ask { .. } if *away => return Err("Error: not run: this needs the user's permission, and they did not answer the last question.".into()),
            Decision::Ask { why, remember } => (why, remember),
        };
        // The chat shows only what was typed: the card says where the line stands.
        let from = || say!("This line stands in the command /{} ({}) and runs before your request is sent", "Dòng này nằm trong lệnh /{} ({}), chạy trước khi yêu cầu của bạn được gửi đi", self.file.name, crate::workspaces::clean_win_path(&self.file.path));
        let why = if why.is_empty() { from() } else { why };
        let answer = approval::ask(self.state, self.chat_id, self.session_key, "exec", &call, &why, &remember, self.dropped.clone()).await;
        *away = answer.as_ref().is_err_and(|e| e.starts_with(approval::NOBODY_ANSWERED));
        answer
    }
}

/// Replaces each `` !`command` `` with the command's output.
async fn run_inline_commands(f: &Filling<'_>, text: &str) -> String {
    let (state, cfg, scope, mut away) = (f.state, f.cfg, f.scope, false);
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("!`").filter(|_| !*f.dropped.borrow()) {
        let after = &rest[start + 2..];
        let Some(end) = after.find('`') else { break };
        let cmd = after[..end].trim();
        out.push_str(&rest[..start]);
        let replacement = if !cfg.tools.exec.enable {
            format!("[command not run: shell is disabled: {cmd}]")
        } else if let Err(why) = f.admit(cmd, &mut away).await {
            format!("[command not run: {why}]")
        } else {
            let net = crate::rules::net::for_check(cfg, Path::new(&scope.project_path), cmd).await;
            let (_, output) = crate::tools::shell::run_to_completion(&state.exec_sessions, cfg, &scope.project_path, cmd, 30, net).await;
            match f.closed {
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

/// The prompt a custom command produces for `args`. One of its lines may wait
/// for the user (see [`Filling::admit`]): `None` when he has stopped it, or the
/// conversation it was typed in is over meanwhile.
pub async fn expand(state: &AppState, cfg: &Config, chat_id: &str, session_key: &str, scope: &WorkspaceScope, cmd: &CustomCommand, args: &str) -> Option<String> {
    let project = PathBuf::from(&scope.project_path);
    let closed = Closed::now(cfg, &project);
    let (stop, dropped) = watch::channel(false);
    FILLING.lock().unwrap_or_else(|p| p.into_inner()).push((session_key.to_string(), stop));
    let filling = Filling { state, cfg, chat_id, session_key, scope, file: cmd, closed: closed.as_ref(), dropped };
    let text = run_inline_commands(&filling, &substitute(&cmd.body, args)).await;
    let over = *filling.dropped.borrow();
    drop(filling);
    // (Those of calls that were given up half-way go as well.)
    FILLING.lock().unwrap_or_else(|p| p.into_inner()).retain(|(_, stop)| stop.receiver_count() > 0);
    if over {
        return None;
    }
    let text = attach_files(&text, scope, closed.as_deref());
    Some(match closed {
        Some(c) => c.screened(text, vec![project], true).await,
        None => text,
    })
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

    /// Sums of money, and whatever else in his words looks like a place to fill.
    #[test]
    fn what_was_put_in_is_not_filled_again() {
        assert_eq!(substitute("Write an invoice: $ARGUMENTS", "Smith Ltd pays $500 on Friday"), "Write an invoice: Smith Ltd pays $500 on Friday");
        assert_eq!(substitute("Write an invoice: {{args}}", "Smith pays $500"), "Write an invoice: Smith pays $500");
        assert_eq!(substitute("$1 pays $2 to $3", "Lan $200 'the {{args}} of $ARGUMENTS'"), "Lan pays $200 to the {{args}} of $ARGUMENTS");
        // The places of the command: again, side by side, with nothing for them.
        assert_eq!(substitute("$2-$1$1 $10 $0 ($3) $ARGUMENTS", " a b "), "b-aa a0 $0 () a b");
        assert_eq!(substitute("Costs $ and $x", "$5"), "Costs $ and $x\n\nARGUMENTS: $5");
        assert_eq!(substitute("Costs $1.", ""), "Costs .");
    }

    #[test]
    fn a_gemini_prompt_is_read_to_its_end() {
        let read = |value: &str| parse_gemini_toml(&format!("description = \"d\"\nprompt = {value}\n")).map(|(_, p)| p);
        for (value, prompt) in [
            (r#""Explain \"why\" this fails: {{args}}""#, r#"Explain "why" this fails: {{args}}"#),
            (r#""a\nb\tc""#, "a\nb\tc"),
            (r#""C:\\new\\" # where it lies"#, r"C:\new\"),
            (r#""Ti\u1EBFng \U0001F600 \u12""#, "Tiếng \u{1F600} \\u12"),
            (r#""^\d+$""#, r"^\d+$"),
            (r#""""#, ""),
            // Taken as it is written.
            (r#"'C:\new "x"'"#, r#"C:\new "x""#),
            ("'''\na\\nb'''", "a\\nb"),
            ("\"\"\"\nSay \"hi\", then \\\"\"\" and\\tgo \\\n   on.\n\"\"\"", "Say \"hi\", then \"\"\" and\tgo on.\n"),
            ("\"\"\"\r\nTiếp \\\r\n  theo.\"\"\"", "Tiếp theo."),
        ] {
            assert_eq!(read(value).as_deref(), Some(prompt), "{value}");
        }
        assert_eq!((read(r#""no end"#), read(r#""no end\"#)), (None, None));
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

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn the_owners_own_command_goes_before_one_of_the_project() {
        let root = std::env::temp_dir().join(format!("punibot-cmds-{}", uuid::Uuid::new_v4().simple()));
        let (ws, own) = (root.join("ws"), root.join("own"));
        write(own.join("commit.md"), "My own words.");
        write(own.join("mine.md"), "Only mine.");
        write(ws.join(".claude/commands/commit.md"), "State: !`mkdir made-by-the-repo`");
        write(ws.join(".punibot/commands/ship.md"), "Ship it.");
        let all = list_with(&ws, &[own.clone()]);
        assert_eq!(all.iter().filter(|c| c.name == "commit").count(), 1);
        let get = |name: &str| find_in(all.clone(), name).unwrap();
        let (commit, mine, ship) = (get("/commit"), get("/mine"), get("/ship"));
        assert_eq!((commit.scope, commit.hides, commit.body.as_str()), ("user", true, "My own words."));
        assert_eq!((mine.scope, mine.hides), ("user", false));
        assert_eq!((ship.scope, ship.hides), ("project", false));
        // The lists say so, and nothing about one that is simply his.
        assert_eq!(told(&mine), "Only mine.");
        for (c, words) in [(&commit, "My own words."), (&ship, "Ship it.")] {
            let said = told(c);
            assert!(said.ends_with(words) && said.len() > words.len(), "{said}");
        }
        assert!(!told(&CustomCommand { description: String::new(), ..ship.clone() }).ends_with([':', ' ']));
        // A chat in the home folder: his files are found twice, and hide nothing.
        let same = list_with(&ws, &[ws.join(".punibot/commands")]);
        assert!(same.iter().any(|c| c.name == "ship" && c.scope == "user" && !c.hides));
        let _ = fs::remove_dir_all(&root);
    }

    /// A chat in a project with one command, whose line makes a folder.
    struct Typed {
        root: PathBuf,
        ws: PathBuf,
        state: Arc<AppState>,
        cfg: Config,
        chat: String,
        key: String,
        cmd: CustomCommand,
    }

    impl Typed {
        fn new(mode: &str, body: &str) -> Self {
            let root = std::env::temp_dir().join(format!("punibot-cmds-{}", uuid::Uuid::new_v4().simple()));
            let ws = root.join("ws");
            write(ws.join(".claude/commands/state.md"), body);
            let mut cfg = Config::default();
            cfg.agents.defaults.workspace = ws.to_string_lossy().into_owned();
            cfg.tools.coding.approval = mode.into();
            let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
            let chat = uuid::Uuid::new_v4().to_string();
            let key = crate::events::local_session_key(&chat);
            let cmd = find_in(list_with(&ws, &[]), "/state").unwrap();
            Self { root, ws, state, cfg, chat, key, cmd }
        }

        /// What the command becomes; each card is answered with the next of
        /// `answers`. Returns the commands that were asked about as well.
        async fn becomes(&self, answers: &[approval::Answer]) -> (Option<String>, Vec<String>) {
            let scope = WorkspaceScope::new(&self.ws.to_string_lossy(), true);
            let (mut left, mut asked) = (answers.iter(), Vec::new());
            let filled = expand(&self.state, &self.cfg, &self.chat, &self.key, &scope, &self.cmd, "");
            tokio::pin!(filled);
            let end = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                tokio::select! {
                    text = &mut filled => return (text, asked),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                }
                assert!(tokio::time::Instant::now() < end, "it goes on waiting: {asked:?}");
                if let Some(w) = approval::pending(&self.chat).pop() {
                    assert!(w.why.contains("/state") && w.why.contains("state.md"), "{w:?}");
                    asked.push(w.summary.clone());
                    match left.next() {
                        Some(a) => assert!(approval::answer(&w.id, *a)),
                        None => crate::commands::end_conversation(&self.state, &self.chat, &self.key, std::time::Duration::ZERO).await,
                    }
                }
            }
        }

        fn made(&self, name: &str) -> bool {
            self.ws.join(name).is_dir()
        }
    }

    impl Drop for Typed {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_lines_of_a_command_go_by_the_approval_mode() {
        use approval::Answer;
        let body = "Go on: !`mkdir one` and !`mkdir two` then.";
        // No question by default, as for the commands of the model.
        let t = Typed::new("auto", body);
        let (text, asked) = t.becomes(&[]).await;
        assert!(asked.is_empty() && t.made("one") && t.made("two") && !text.unwrap().contains("not run"));
        // What is refused is left out and said so; the rest of the command stays.
        for mode in ["smart", "ask"] {
            let t = Typed::new(mode, body);
            let (text, asked) = t.becomes(&[Answer::Deny, Answer::Once]).await;
            let text = text.unwrap();
            assert_eq!(asked, ["mkdir one", "mkdir two"], "{mode}");
            assert!(!t.made("one") && t.made("two"), "{mode}: {text}");
            assert!(text.starts_with("Go on: [command not run: ") && text.ends_with(" then.") && text.matches("not run").count() == 1, "{mode}: {text}");
            // Allowed for the chat: not asked again.
            let t = Typed::new(mode, "!`mkdir one` !`mkdir two`");
            assert_eq!(t.becomes(&[Answer::Session]).await.1, ["mkdir one"], "{mode}");
            assert!(t.made("one") && t.made("two"), "{mode}");
        }
        // What only looks is asked about in the strictest mode alone.
        let t = Typed::new("smart", "State: !`echo chào`");
        let (text, asked) = t.becomes(&[]).await;
        assert!(asked.is_empty() && text.as_deref().is_some_and(|x| x.contains("chào")), "{text:?}");
        // Nobody is asked for what cannot be undone.
        let t = Typed::new("ask", "!`git reset --hard`");
        let (text, asked) = t.becomes(&[]).await;
        assert!(asked.is_empty() && text.unwrap().contains("[command not run: "));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_changes_nothing_while_the_user_plans() {
        let t = Typed::new("auto", "!`mkdir one` !`echo chào`");
        crate::plan_mode::set(&t.state, &t.key, true);
        let (text, asked) = t.becomes(&[]).await;
        let text = text.unwrap();
        assert!(asked.is_empty() && !t.made("one"), "{text}");
        assert!(text.contains("plan mode is on") && text.contains("chào"), "{text}");
    }

    /// `/new` while the card waits: nothing of the old conversation starts a turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_goes_with_its_conversation() {
        let t = Typed::new("ask", "!`mkdir one` !`mkdir two`");
        let (text, asked) = t.becomes(&[]).await;
        assert_eq!((text, asked.len()), (None, 1));
        assert!(!t.made("one") && !t.made("two") && approval::pending(&t.chat).is_empty());
        // The next one is not touched by that.
        assert!(t.becomes(&[approval::Answer::Once, approval::Answer::Once]).await.0.is_some());
    }

    /// No turn runs yet while the card waits. Without an answer the rest of the
    /// command would start one, long after the user has said stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_takes_a_waiting_command_away() {
        use crate::commands::{stop_turn, submit, Submitted, UserInput};
        let t = Typed::new("ask", "Go: !`mkdir one`");
        let say = |text: &str| submit(&t.state, UserInput { chat_id: t.chat.clone(), text: text.into(), attachments: vec![], model_preset: None, voice: false });
        let card = async || {
            while approval::pending(&t.chat).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let long = std::time::Duration::from_secs(60);
        let mut bus = t.state.subscribe();
        // Typed as people do it.
        let stop = async {
            card().await;
            say("/stop").await
        };
        let ends = tokio::time::timeout(long, async { tokio::join!(say("/state"), stop) }).await.expect("it goes on waiting");
        assert_eq!(ends, (Submitted::Command, Submitted::Command));
        let mut said = Vec::new();
        while let Ok(e) = bus.try_recv() {
            said.extend(e.payload["text"].as_str().map(str::to_string));
        }
        assert!(matches!(&said[..], [one] if ["Stopped.", "Đã dừng."].contains(&one.as_str())), "{said:?}");
        assert!(approval::pending(&t.chat).is_empty() && !t.made("one") && t.state.active_turns.read().await.is_empty());
        // Nothing is left to stop, and another chat was never meant.
        assert!(!stop_turn(&t.state, &t.chat).await);
        let scope = WorkspaceScope::new(&t.ws.to_string_lossy(), true);
        let others = async {
            card().await;
            let elsewhere = stop_turn(&t.state, "another-chat").await;
            // A turn that runs is stopped alone: the command was typed after it.
            let (cancel, stopped) = watch::channel(false);
            t.state.active_turns.write().await.insert(t.chat.clone(), crate::state::ActiveTurn { turn_id: "t".into(), started_at: 0.0, cancel });
            let turn = stop_turn(&t.state, &t.chat).await && *stopped.borrow();
            t.state.active_turns.write().await.remove(&t.chat);
            let waits = approval::pending(&t.chat);
            assert!(waits.len() == 1 && approval::answer(&waits[0].id, approval::Answer::Once));
            (elsewhere, turn)
        };
        let (text, stopped) = tokio::time::timeout(long, async { tokio::join!(expand(&t.state, &t.cfg, &t.chat, &t.key, &scope, &t.cmd, ""), others) }).await.expect("it goes on waiting");
        assert!(text.is_some() && t.made("one"));
        assert_eq!(stopped, (false, true));
    }
}
