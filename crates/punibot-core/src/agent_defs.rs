//! The kinds of subagents `spawn` can start: what each is for, what it is told
//! and which tools it gets.
//!
//! Four are built in (`assets/agents/*.md`): `general`, `explore`, `plan` and
//! `review`. More come from Markdown files with front matter, in the folders
//! other CLIs use too, so agents written for Claude Code, OpenCode, Gemini CLI
//! or Copilot work as they are. A file takes the place of the built-in agent of
//! the same name; one without text only changes the settings it names
//! (`explore.md` with just `model: fast`). The first file with a name wins: the
//! project's (the folder worked in before the repository root), then
//! `<data>/agents`, then the home folder's.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

use crate::coding::command_risk::{self, Dialect};
use crate::frontmatter::{self, field, flag, list, text, Doc};
use crate::state::AppState;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    /// Its part of the system prompt: what it is given, what it has to return.
    pub prompt: String,
    /// The tools it gets by their names here (`mcp_github_*`: all of a server);
    /// `None`: every tool a subagent may have.
    pub tools: Option<Vec<String>>,
    pub denied: Vec<String>,
    /// The model as the file names it (a preset, "sonnet", "provider/model").
    pub model: Option<String>,
    /// Only looks: no call that changes anything, see [`AgentDef::refuses`].
    pub read_only: bool,
    pub max_rounds: Option<u32>,
    /// "builtin", or the file it comes from.
    pub source: String,
}

/// Never for a subagent: starting others, and what belongs to the chat itself.
const PARENT_ONLY: &[&str] = &["spawn", "coding_agent", "todo_write", "ask_user", "present_plan", "create_goal", "update_goal"];

const GENERAL: &str = include_str!("../../../assets/agents/general.md");
const EXPLORE: &str = include_str!("../../../assets/agents/explore.md");
const PLAN: &str = include_str!("../../../assets/agents/plan.md");
const REVIEW: &str = include_str!("../../../assets/agents/review.md");

/// What agents from files are told besides their own text.
const REPORTING: &str = "You were started by another agent with one task. Your last message is the only thing it sees of your work, so put everything it needs in there: what you did or found (files as `path:line`), how it was checked, and what is open. \
Nobody can answer questions: take the most sensible reading and say what you assumed. A message without a tool call ends your work.";

fn matches(list: &[String], tool: &str) -> bool {
    list.iter().any(|p| match p.strip_suffix('*') {
        Some(start) => tool.starts_with(start),
        None => p == tool,
    })
}

impl AgentDef {
    /// Whether the agent gets this tool.
    pub fn allows(&self, tool: &str) -> bool {
        if PARENT_ONLY.contains(&tool) || matches(&self.denied, tool) {
            return false;
        }
        let Some(tools) = &self.tools else { return true };
        // Tools of MCP servers are reached through these two.
        matches(tools, tool) || (matches!(tool, "tool_search" | "call_tool") && tools.iter().any(|t| t.starts_with("mcp_")))
    }

    /// Why the agent may not make this call (the text is the tool's answer);
    /// `None` when it may. A read-only agent may look, and run the project's
    /// checks (build, type check, tests).
    pub fn refuses(&self, state: &AppState, tool: &str, args: &Value) -> Option<String> {
        let get = |k: &str| args.get(k).and_then(Value::as_str);
        let wanted = if tool == "call_tool" { get("name").unwrap_or(tool) } else { tool };
        if !self.allows(tool) || !self.allows(wanted) {
            return Some(format!("Error: the agent '{}' may not use {wanted}. Do it with the tools you have, or say in your report what could not be done.", self.name));
        }
        if !self.read_only || crate::tools::reads_only(state, tool, args) {
            return None;
        }
        let harmless = match tool {
            "exec" => runs_checks(crate::tools::shell::command_of(args).unwrap_or("")),
            // Waiting for its own command is looking; typing into one is not.
            // Its older form can also start a command.
            "exec_session" if get("action") == Some("start") => return self.refuses(state, "exec", &json!({ "command": get("command") })),
            "exec_session" => args.get("input").is_none_or(Value::is_null),
            _ => false,
        };
        (!harmless).then(|| format!("Error: the agent '{}' only looks and runs checks; this would change something. Nothing was done. Put into your report what should be changed.", self.name))
    }
}

/// Whether a command only builds or tests the project, besides looking.
fn runs_checks(command: &str) -> bool {
    // `.venv\Scripts\python.exe -m pytest` is judged as `pytest`.
    let mut plain = command.to_string();
    for part in [".venv\\Scripts\\", ".venv/Scripts/", "venv\\Scripts\\", "venv/Scripts/", ".\\", "./", "python.exe -m ", "python3 -m ", "python -m ", "py -m "] {
        plain = plain.replace(part, "");
    }
    // What stands in front of a check without changing what it does, and a
    // runner that is no command of its own.
    static FRONT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(^|&&|;)\s*(?:(?:(?:RUST_BACKTRACE|RUST_LOG|CARGO_TERM_COLOR|CARGO_BUILD_JOBS|CI|FORCE_COLOR|NO_COLOR|PYTHONUTF8|PYTHONIOENCODING|NODE_ENV)=[\w.:-]*|timeout\s+\d+[smh]?)\s+)+").expect("regex")
    });
    let plain = FRONT.replace_all(&plain, "$1 ").replace("node --test", "mocha");
    let dialect = crate::tools::shell_pick::pick(&plain, None).map(|p| p.dialect()).unwrap_or(Dialect::PowerShell);
    command_risk::remember_as(&plain, dialect).is_some_and(|what| what.iter().all(|w| crate::coding::verify::is_check_command(w)))
}

// -------------------------------------------------------------- definitions

fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Tools of PUNI, for reading the names other CLIs give them.
const OURS: &[&str] = &[
    "read_file", "write_file", "edit_file", "apply_patch", "list_dir", "find_files", "grep", "rg", "exec", "exec_session", "list_exec_sessions", "web_search", "web_fetch", "skill", "git", "code_search", "lsp", "todo_write", "spawn", "ask_user", "memory", "tool_search", "message", "cron",
];

/// Names that stand for several tools here, written as [`plain`] has them.
const GROUPS: &[(&[&str], &[&str])] = &[
    (&["exec", "bash", "shell", "powershell", "execute", "terminal"], &["exec", "exec_session", "list_exec_sessions"]),
    (&["edit", "multiedit", "notebookedit", "replace"], &["edit_file", "apply_patch"]),
    (&["glob"], &["find_files", "list_dir"]),
    (&["grep"], &["grep", "rg"]),
    (&["search"], &["grep", "rg", "find_files", "list_dir", "code_search"]),
    (&["web"], &["web_fetch", "web_search"]),
    (&["toolsearch"], &["tool_search", "call_tool"]),
];

/// What a tool named in an agent file is called here. `Bash(git diff:*)` is the
/// whole tool: its rules for single commands are not known here.
fn ours(name: &str) -> Vec<String> {
    let name = name.split('(').next().unwrap_or(name).trim();
    if name == "*" || name.eq_ignore_ascii_case("all") {
        return vec!["*".into()];
    }
    // `mcp__server__tool` (Claude Code), `server/tool` (Copilot), `mcp_server_*` (Gemini CLI).
    let mcp = name.strip_prefix("mcp__").map(|r| r.split_once("__").unwrap_or((r, "*"))).or_else(|| name.split_once('/'));
    if let Some((server, tool)) = mcp {
        let all = tool.is_empty() || tool == "*";
        return vec![if server == "*" { "mcp_*".into() } else if all { format!("{}*", crate::mcp::tool_name(&format!("mcp_{server}_"))) } else { crate::mcp::tool_name(&format!("mcp_{server}_{tool}")) }];
    }
    if name.starts_with("mcp_") {
        return vec![name.to_string()];
    }
    static DEFS: OnceLock<Vec<Value>> = OnceLock::new();
    let defs = DEFS.get_or_init(|| OURS.iter().map(|n| json!({ "function": { "name": n } })).collect());
    let group = |n: &str| GROUPS.iter().find(|(theirs, _)| theirs.contains(&plain(n).as_str())).map(|(_, here)| here.iter().map(|t| t.to_string()).collect::<Vec<_>>());
    let mut out = group(name).unwrap_or_else(|| {
        let real = crate::tools::repair::resolve_name(defs, name).unwrap_or(name);
        group(real).unwrap_or_else(|| vec![real.to_string()])
    });
    // OpenCode and Copilot mean every way to write by it, Claude Code's `Edit` only changes.
    if name == "edit" {
        out.push("write_file".into());
    }
    out
}

fn all_of_ours(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in names.iter().flat_map(|n| ours(n)) {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// Tool names of a field: a list, or text with commas or blanks between them.
fn tool_list(v: &Value) -> Vec<String> {
    list(v)
        .iter()
        .flat_map(|s| {
            let mut depth = 0;
            s.split(move |c: char| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0 && c.is_whitespace()
            })
            .map(str::to_string)
            .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// `{write: false, "*": true}` (OpenCode): what is off, and what is on when
/// everything else is off.
fn switches(m: &Map<String, Value>) -> (Option<Vec<String>>, Vec<String>) {
    let named = |on: bool| all_of_ours(m.iter().filter(|(k, v)| *k != "*" && flag(v) == Some(on)).map(|(k, _)| k.clone()).collect());
    let only = m.get("*").and_then(flag) == Some(false);
    (only.then(|| named(true)), named(false))
}

/// Tools that can change something; an agent with none of them only looks.
const CHANGING: &[&str] = &["exec", "write_file", "edit_file", "apply_patch", "run_cli_app", "call_tool", "message", "send_session_message", "memory", "cron", "generate_image", "text_to_speech", "island", "my"];

/// Puts what the front matter says into `def`.
fn apply(def: &mut AgentDef, fields: &Map<String, Value>) {
    let get = |names: &[&str]| names.iter().find_map(|n| field(fields, n)).filter(|v| !v.is_null());
    if let Some(v) = get(&["description"]) {
        def.description = text(v).split_whitespace().collect::<Vec<_>>().join(" ");
    }
    match get(&["tools"]) {
        Some(Value::Object(m)) => {
            let (only, off) = switches(m);
            def.tools = only.or(def.tools.take());
            def.denied.extend(off);
        }
        Some(v) => def.tools = Some(all_of_ours(tool_list(v))).filter(|t| !t.contains(&"*".to_string())),
        None => {}
    }
    if let Some(v) = get(&["disallowed-tools", "exclude-tools", "denied-tools"]) {
        def.denied.extend(all_of_ours(tool_list(v)));
    }
    // OpenCode's `permission: {edit: deny, bash: {…}}`. Rules for single commands are left to PUNI's own questions.
    if let Some(Value::Object(m)) = get(&["permission", "permissions"]) {
        let off = m.iter().filter(|(_, v)| v.as_str() == Some("deny")).map(|(k, _)| k.clone()).collect();
        def.denied.extend(all_of_ours(off));
    }
    if let Some(v) = get(&["model", "models"]) {
        let name = match v {
            Value::Array(a) => a.first().map(text).unwrap_or_default(),
            v => text(v),
        };
        def.model = Some(name).filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("inherit"));
    }
    if let Some(n) = get(&["max-turns", "max-rounds", "steps", "max-steps"]).and_then(|v| text(v).parse::<u32>().ok()) {
        def.max_rounds = Some(n.clamp(1, 500));
    }
    let looks = def.tools.as_ref().is_some_and(|t| !t.iter().any(|t| CHANGING.contains(&t.as_str()) || t.starts_with("mcp_")));
    let said = get(&["read-only"]).and_then(flag);
    let plans = get(&["permission-mode"]).is_some_and(|v| text(v).eq_ignore_ascii_case("plan"));
    def.read_only = said.unwrap_or(def.read_only || looks || plans);
}

fn builtin() -> &'static [AgentDef] {
    static ALL: OnceLock<Vec<AgentDef>> = OnceLock::new();
    ALL.get_or_init(|| {
        [GENERAL, EXPLORE, PLAN, REVIEW]
            .iter()
            .map(|raw| {
                let doc = Doc::new(raw);
                let mut def = AgentDef { name: field(&doc.fields, "name").map(text).unwrap_or_default(), prompt: doc.body().to_string(), source: "builtin".into(), ..Default::default() };
                apply(&mut def, &doc.fields);
                def
            })
            .collect()
    })
}

/// Agent folders of a project, the one that counts most first.
const PROJECT_AGENTS: &[&str] = &[".punibot/agents", ".claude/agents", ".opencode/agents", ".opencode/agent", ".gemini/agents", ".github/agents"];
/// Those in the user's home folder.
const HOME_AGENTS: &[&str] = &[".claude/agents", ".config/opencode/agents", ".config/opencode/agent"];

/// The agents there are for work in `project`: the built-in ones first, then
/// those from files. `data`: PUNI's data folder.
pub fn all(project: &Path, data: &Path) -> Vec<AgentDef> {
    let home = dirs::home_dir();
    let mut folders: Vec<PathBuf> = Vec::new();
    for dir in crate::skills::project_dirs(project).iter().rev() {
        folders.extend(PROJECT_AGENTS.iter().map(|d| dir.join(d)));
    }
    folders.push(data.join("agents"));
    folders.extend(home.iter().flat_map(|h| HOME_AGENTS.iter().map(|d| h.join(d))));
    collect(&folders)
}

fn collect(folders: &[PathBuf]) -> Vec<AgentDef> {
    let mut defs = builtin().to_vec();
    let mut named: Vec<String> = Vec::new();
    for folder in folders {
        let files = walkdir::WalkDir::new(folder).min_depth(1).max_depth(3).sort_by_file_name().into_iter().flatten().take(300);
        for file in files.filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("md"))) {
            let path = file.path();
            let Some(doc) = frontmatter::read(path) else { continue };
            let f = &doc.fields;
            // A README between them has no front matter.
            if f.is_empty() {
                continue;
            }
            let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let mut name: String = field(f, "name").map(text).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join("-").chars().filter(|c| !c.is_control()).take(64).collect();
            if name.is_empty() {
                name = stem.trim_end_matches(".agent").to_string();
            }
            let key = name.to_lowercase();
            if named.contains(&key) {
                continue;
            }
            let says = |k: &str, v: &str| field(f, k).map(text).is_some_and(|t| t.eq_ignore_ascii_case(v));
            // Main agents (OpenCode) and agents on other machines (Gemini CLI) are no subagents.
            if says("mode", "primary") || says("kind", "remote") {
                continue;
            }
            let at = defs.iter().position(|d| d.name.to_lowercase() == key);
            if field(f, "disable").or_else(|| field(f, "disabled")).and_then(flag) == Some(true) {
                named.push(key);
                if let Some(i) = at {
                    defs.remove(i);
                }
                continue;
            }
            let body = doc.body();
            let mut def = match at {
                Some(i) if body.is_empty() => defs[i].clone(),
                _ if body.is_empty() => continue,
                _ => {
                    let names = crate::skills::tool_names_note(body).map(|n| format!("\n\n{n}")).unwrap_or_default();
                    AgentDef { name: name.clone(), prompt: format!("{body}\n\n{REPORTING}{names}"), ..Default::default() }
                }
            };
            apply(&mut def, f);
            if def.description.is_empty() {
                def.description = body.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).unwrap_or("").chars().take(200).collect();
            }
            def.source = crate::workspaces::clean_win_path(path);
            named.push(key);
            match at {
                Some(i) => defs[i] = def,
                None => defs.push(def),
            }
        }
    }
    defs
}

/// Other names people and models use for the built-in agents.
const ALIASES: &[(&str, &[&str])] = &[
    ("general", &["", "generalpurpose", "generalist", "default", "auto", "worker", "task", "coder", "builder", "build", "implementer"]),
    ("explore", &["explorer", "exploration", "scout", "search", "searcher", "finder", "investigator", "codebaseinvestigator", "codeexplorer", "research", "researcher", "librarian"]),
    ("plan", &["planner", "planning", "architect"]),
    ("review", &["reviewer", "codereview", "codereviewer", "critic", "verifier", "validator", "audit", "auditor"]),
];

/// An agent by its name: capitals, dashes and a "-agent" at the end do not
/// matter, and the usual other names of the built-in ones are known. An empty
/// name is `general`.
pub fn find<'a>(defs: &'a [AgentDef], name: &str) -> Option<&'a AgentDef> {
    let by = |want: &str| defs.iter().find(|d| plain(&d.name) == want);
    let want = plain(name);
    let short = want.strip_suffix("subagent").or_else(|| want.strip_suffix("agent")).unwrap_or(&want);
    by(&want).or_else(|| by(short)).or_else(|| ALIASES.iter().find(|(_, other)| other.contains(&short)).and_then(|(real, _)| by(real)))
}

/// One line per agent for the description of `spawn`, `max_chars` at most.
pub fn roster(defs: &[AgentDef], max_chars: usize) -> String {
    let items: Vec<(&str, String)> = defs.iter().map(|d| (d.name.as_str(), format!("{}{}", if d.read_only { "(changes nothing) " } else { "" }, d.description))).collect();
    if let Some(lines) = crate::skills::fit_lines(&items, max_chars) {
        return lines.join("\n");
    }
    let mut out = String::new();
    for (name, _) in &items {
        if out.chars().count() + name.chars().count() + 2 > max_chars {
            break;
        }
        out.push_str(if out.is_empty() { "" } else { ", " });
        out.push_str(name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("punibot-agents-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn built_in_agents_have_their_limits() {
        let defs = collect(&[]);
        assert_eq!(defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["general", "explore", "plan", "review"]);
        for d in &defs {
            assert!(!d.description.is_empty() && d.source == "builtin" && d.model.is_none(), "{}", d.name);
            let lines = d.prompt.lines().filter(|l| !l.trim().is_empty()).count();
            assert!((15..=40).contains(&lines), "{}: {lines} lines", d.name);
            assert!(d.prompt.contains("last message"), "{} must know what is seen of it", d.name);
            assert!(d.prompt.contains("message without a tool call ends your work") && d.prompt.contains("relative to the working folder") && d.prompt.contains("Git Bash"), "{}", d.name);
            for t in ["spawn", "coding_agent", "todo_write", "ask_user", "update_goal"] {
                assert!(!d.allows(t), "{} {t}", d.name);
            }
            assert!(d.allows("read_file") && d.allows("exec") && d.allows("skill"), "{}", d.name);
        }
        let general = &defs[0];
        assert!(general.tools.is_none() && !general.read_only && general.allows("write_file") && general.allows("mcp_x_y") && general.allows("call_tool"));
        for d in &defs[1..] {
            assert!(d.read_only && d.max_rounds.is_some(), "{}", d.name);
            for t in ["write_file", "edit_file", "apply_patch", "message", "cron", "memory", "generate_image"] {
                assert!(!d.allows(t), "{} {t}", d.name);
            }
        }
        assert!(defs[1].allows("exec_session") && defs[1].allows("tool_search") && !defs[3].allows("call_tool"));
    }

    #[test]
    fn files_of_other_clis() {
        let root = tmp("files");
        let repo = root.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        put(&repo, ".claude/agents/reviewer.md", "---\nname: rust-reviewer\ndescription: Use this agent when: code changed\ntools: Read, Grep, Glob, Bash(git diff:*), mcp__github__get_issue\nmodel: sonnet\nmaxTurns: 12\n---\nYou review Rust. Use the Bash tool.");
        put(&repo, ".claude/agents/README.md", "# Our agents");
        put(&repo, ".opencode/agent/docs.md", "---\ndescription: Writes docs\nmode: subagent\npermission:\n  edit: deny\n  bash:\n    \"*\": ask\ntools:\n  webfetch: false\nsteps: 7\n---\nWrite docs.");
        put(&repo, ".opencode/agent/main.md", "---\ndescription: The main one\nmode: primary\n---\nBuild.");
        put(&repo, ".github/agents/triage.agent.md", "---\ndescription: Sorts issues\ntools: [\"read\", \"search\", \"github/*\"]\nmodel: inherit\n---\nSort them.");
        put(&repo, ".gemini/agents/far.md", "---\nname: far\ndescription: Elsewhere\nkind: remote\n---\nx");
        put(&repo, "app/.punibot/agents/explore.md", "---\nmodel: fast\nmax_rounds: 9\n---\n");
        put(&repo, ".punibot/agents/explore.md", "---\nmodel: slow\n---\n");
        put(&repo, ".punibot/agents/plan.md", "---\ndisable: true\n---\n");
        let data = root.join("data");
        put(&data, "agents/rust-reviewer.md", "---\ndescription: loses\n---\nNo.");
        put(&data, "agents/general.md", "---\ndescription: Mine\n---\nMy own general agent.");
        put(&data, "agents/reader.md", "---\ndescription: Reads\ntools:\n  \"*\": false\n  read: true\n  grep: true\n---\nRead.");

        let mut folders: Vec<PathBuf> = Vec::new();
        for d in crate::skills::project_dirs(&repo.join("app")).iter().rev() {
            folders.extend(PROJECT_AGENTS.iter().map(|p| d.join(p)));
        }
        folders.push(data.join("agents"));
        let defs = collect(&folders);
        assert_eq!(defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["general", "explore", "review", "rust-reviewer", "docs", "triage", "reader"]);
        let get = |n: &str| find(&defs, n).unwrap();

        let r = get("rust-reviewer");
        assert_eq!(r.description, "Use this agent when: code changed");
        assert_eq!(r.tools.as_deref().unwrap(), strings(&["read_file", "grep", "rg", "find_files", "list_dir", "exec", "exec_session", "list_exec_sessions", "mcp_github_get_issue"]));
        assert_eq!((r.model.as_deref(), r.max_rounds, r.read_only), (Some("sonnet"), Some(12), false));
        assert!(r.prompt.starts_with("You review Rust.") && r.prompt.contains("only thing it sees") && r.prompt.ends_with("Bash is exec."), "{}", r.prompt);
        assert!(r.allows("call_tool") && !r.allows("edit_file") && r.source.ends_with("reviewer.md"));

        let d = get("docs");
        assert!(d.tools.is_none() && d.max_rounds == Some(7));
        assert!(!d.allows("edit_file") && !d.allows("write_file") && !d.allows("apply_patch") && !d.allows("web_fetch") && d.allows("exec") && d.allows("web_search"));
        let t = get("triage");
        assert!(t.allows("grep") && t.allows("code_search") && t.allows("mcp_github_list") && !t.allows("mcp_gitlab_list") && !t.allows("exec") && t.model.is_none());
        let reader = get("reader");
        assert!(reader.read_only && reader.allows("grep") && !reader.allows("web_fetch"), "{reader:?}");

        // Settings alone change the built-in agent, its text stays.
        let e = get("explore");
        assert_eq!((e.model.as_deref(), e.max_rounds, e.read_only), (Some("fast"), Some(9), true));
        assert!(e.prompt.contains("change nothing") && e.source.contains("app"));
        assert_eq!(get("general").prompt.lines().next(), Some("My own general agent."));
        assert!(find(&defs, "plan").is_none(), "switched off");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn names_of_tools() {
        for (theirs, here) in [
            ("Read", vec!["read_file"]),
            ("MultiEdit", vec!["edit_file", "apply_patch"]),
            ("edit", vec!["edit_file", "apply_patch", "write_file"]),
            ("Write", vec!["write_file"]),
            ("Shell", vec!["exec", "exec_session", "list_exec_sessions"]),
            ("run_shell_command", vec!["exec", "exec_session", "list_exec_sessions"]),
            ("WebFetch(domain:x.y)", vec!["web_fetch"]),
            ("WebSearch", vec!["web_search"]),
            ("TodoWrite", vec!["todo_write"]),
            ("grep_search", vec!["grep", "rg"]),
            ("mcp__my server__do-it", vec!["mcp_my_server_do-it"]),
            ("mcp__github", vec!["mcp_github_*"]),
            ("mcp__github__*", vec!["mcp_github_*"]),
            ("mcp__*", vec!["mcp_*"]),
            ("mcp_docs_*", vec!["mcp_docs_*"]),
            ("edit_file", vec!["edit_file"]),
            ("Whatever", vec!["Whatever"]),
        ] {
            assert_eq!(ours(theirs), here, "{theirs}");
        }
        assert_eq!(tool_list(&json!("Bash(git add *) Bash(git log, git diff), Read")), ["Bash(git add *)", "Bash(git log, git diff)", "Read"]);
    }

    #[test]
    fn found_by_the_names_people_use() {
        let mut defs = collect(&[]);
        for (name, want) in [("Explore", "explore"), ("explorer", "explore"), ("explore-agent", "explore"), ("codebase_investigator", "explore"), ("general-purpose", "general"), ("", "general"), ("agent", "general"), ("Planner", "plan"), ("code-reviewer", "review")] {
            assert_eq!(find(&defs, name).map(|d| d.name.as_str()), Some(want), "{name}");
        }
        assert!(find(&defs, "painter").is_none());
        defs.push(AgentDef { name: "code-reviewer".into(), ..Default::default() });
        assert_eq!(find(&defs, "Code Reviewer").unwrap().name, "code-reviewer", "a real name comes before another name of a built-in one");
    }

    #[test]
    fn the_roster_keeps_to_its_room() {
        let defs = collect(&[]);
        let full = roster(&defs, 4_000);
        assert!(full.starts_with("- general: Any task") && full.contains("\n- explore: (changes nothing) Finds"), "{full}");
        let short = roster(&defs, 400);
        assert!(short.chars().count() <= 400 && short.lines().count() == 4 && short.contains('…'), "{short}");
        assert_eq!(roster(&defs, 60), "general, explore, plan, review");
        assert_eq!(roster(&defs, 10), "general");
    }

    #[tokio::test]
    async fn read_only_agents_look_and_check() {
        let root = tmp("refuse");
        let state = AppState::new(crate::config::Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let defs = collect(&[]);
        let (general, explore, review) = (&defs[0], &defs[1], &defs[3]);
        let exec = |d: &AgentDef, c: &str| d.refuses(&state, "exec", &json!({ "command": c }));
        for c in ["git status", "Get-ChildItem src", "cargo test -p a --lib", "cargo check; git diff", "npm run test", "python -m pytest tests", ".venv\\Scripts\\python.exe -m pytest -q", "npx vitest run"] {
            assert_eq!(exec(review, c), None, "{c}");
        }
        // As Bash writes them.
        for c in [
            "cd /c/proj/app && cargo test 2>&1 | tail -30", "cargo test --lib 2>&1 | tail -n 40; echo \"exit $?\"", "python3 -m pytest -q 2>&1 | tail -20", ".venv/Scripts/python.exe -m pytest -q", "npx tsc --noEmit 2>&1 | head -50",
            "cat src/a.rs | head -40", "cargo check --all-targets 2>&1 | grep -E '^(error|warning)' | sort | uniq -c", "npm test -- --run 2>/dev/null", "RUST_BACKTRACE=1 cargo test -p a", "timeout 120 cargo test", "make test", "node --test",
        ] {
            assert_eq!(exec(review, c), None, "{c}");
        }
        for c in ["Remove-Item a.txt", "rm jest.config.js", "git commit -m 'cargo test'", "cargo test; Remove-Item x", "npm install", "python deploy.py", "cargo test > out.txt", "timeout 60 rm -rf src", "CI=1 npm install", "PATH=/tmp cargo test", ""] {
            assert!(exec(review, c).is_some_and(|e| e.contains("only looks")), "{c}");
            assert_eq!(exec(general, c), None, "{c}");
        }
        assert!(explore.refuses(&state, "write_file", &json!({ "path": "a" })).unwrap().contains("may not use write_file"));
        assert_eq!(explore.refuses(&state, "read_file", &json!({ "path": "a" })), None);
        assert_eq!(explore.refuses(&state, "exec_session", &json!({ "session_id": "x", "until_exit": true })), None);
        assert!(explore.refuses(&state, "exec_session", &json!({ "session_id": "x", "input": "y\n" })).is_some());
        assert_eq!(review.refuses(&state, "exec_session", &json!({ "action": "start", "command": "cargo test" })), None);
        assert!(review.refuses(&state, "exec_session", &json!({ "action": "start", "command": "rm -rf src" })).is_some());
        // An MCP tool that is not known to only read.
        assert!(explore.refuses(&state, "call_tool", &json!({ "name": "mcp_gh_close_issue" })).is_some());
        assert!(review.refuses(&state, "call_tool", &json!({ "name": "mcp_gh_get" })).unwrap().contains("may not use"));
        let _ = fs::remove_dir_all(&root);
    }
}
