//! Skills: folders with a SKILL.md that say how one kind of task is done well.
//! The system prompt holds only their names and descriptions
//! ([`prompt_section`]); the `skill` tool ([`tool`]) opens one when a task
//! needs it, and the user can start one by typing `/name` ([`typed`]).
//!
//! Where they come from, a later one replacing an earlier one of the same name:
//! built in, the home folders of other coding CLIs, enabled Agent Plugins,
//! `<agent workspace>/skills`, and the project itself, from the repository root
//! down to the working folder. Skills written for Claude Code, Codex, Gemini CLI
//! and the like work as they are: their front matter, `$ARGUMENTS`,
//! `${CLAUDE_SKILL_DIR}` and tool names are understood.

use regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::assets::BuiltinSkills;
use crate::config::Config;
use crate::frontmatter::{self, field, flag, list, text, Doc};
use crate::rules::Closed;
use crate::state::WorkspaceScope;
use crate::workspaces::{clean_win_path, path_is_within};

#[derive(Debug, Clone, Default)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// When to use it, where the author wrote that apart from the description.
    pub when_to_use: String,
    /// What goes behind its name ("[issue] [branch]").
    pub argument_hint: String,
    /// The files it is about (globs).
    pub paths: Vec<String>,
    /// "builtin" | "cli" (another CLI's home folder) | "plugin" | "workspace" | "project"
    pub source: String,
    pub enabled: bool,
    /// Its whole text is in the system prompt.
    pub always: bool,
    /// The user may start it by typing `/name`.
    pub user_invocable: bool,
    /// The model may open it by itself.
    pub model_invocable: bool,
    pub raw_markdown: String,
    /// SKILL.md on disk (`None`: built in).
    pub path: Option<PathBuf>,
    pub dir: Option<PathBuf>,
    /// The systems it is for; empty: all. No chat is offered a skill for others.
    pub os: Vec<String>,
}

impl SkillInfo {
    /// It is (also) for the system PUNI runs on.
    pub fn runs_here(&self) -> bool {
        let here: &[&str] = if cfg!(windows) {
            &["windows", "win32", "win"]
        } else if cfg!(target_os = "macos") {
            &["macos", "darwin", "mac"]
        } else {
            &["linux"]
        };
        self.os.is_empty() || self.os.iter().map(|o| o.to_lowercase()).any(|o| here.contains(&o.as_str()) || matches!(o.as_str(), "all" | "any" | "*"))
    }
}

const CLI: &str = "cli";

// ------------------------------------------------------------------ sources

/// Skill folders in the user's home that other coding CLIs use.
pub fn skill_dirs_of_other_clis() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    [".agents/skills", ".claude/skills", ".codex/skills", ".gemini/skills", ".config/opencode/skills", ".config/agents/skills", ".copilot/skills"].iter().map(|d| home.join(d)).collect()
}

/// Skill folders of a project; the last one counts most.
const PROJECT_SKILLS: &[&str] = &[".opencode/skills", ".github/skills", ".gemini/skills", ".codex/skills", ".claude/skills", ".agents/skills", ".punibot/skills"];

/// The folders whose skills and agents belong to a project: the repository root
/// down to `project`. The home folder and drive roots are nobody's project.
pub(crate) fn project_dirs(project: &Path) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let same = |a: &Path, b: &Path| path_is_within(a, b) && path_is_within(b, a);
    crate::coding::project::instruction_dirs(project).into_iter().filter(|d| d.parent().is_some() && !home.as_deref().is_some_and(|h| same(h, d))).collect()
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn new_skill(doc: &Doc, folder: &str, source: &str) -> SkillInfo {
    let f = &doc.fields;
    let get = |k: &str| field(f, k).map(text).unwrap_or_default();
    let mut name: String = one_line(&get("name")).chars().filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '`')).take(64).collect();
    if name.is_empty() {
        name = folder.to_string();
    }
    let mut description = get("description");
    if description.is_empty() {
        description = doc.body().lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with(['#', '<', '!', '|', '`'])).unwrap_or("").chars().take(200).collect();
    }
    // `os: [win32]`, `platforms: [linux, macos]`, or inside `metadata: {openclaw: {os: […]}}`.
    let systems = |m: &Map<String, Value>| ["os", "platforms", "platform"].iter().find_map(|k| m.get(*k)).map(list).unwrap_or_default();
    let mut os = systems(f);
    if let Some(Value::Object(meta)) = f.get("metadata").filter(|_| os.is_empty()) {
        os = meta.values().filter_map(Value::as_object).map(&systems).find(|o| !o.is_empty()).unwrap_or_default();
    }
    SkillInfo {
        name,
        description,
        when_to_use: get("when_to_use"),
        argument_hint: get("argument-hint"),
        paths: field(f, "paths").or_else(|| field(f, "globs")).map(list).unwrap_or_default(),
        source: source.to_string(),
        enabled: true,
        always: field(f, "always").and_then(flag) == Some(true),
        user_invocable: field(f, "user-invocable").and_then(flag) != Some(false),
        model_invocable: field(f, "disable-model-invocation").and_then(flag) != Some(true),
        raw_markdown: doc.raw.clone(),
        path: None,
        dir: None,
        os,
    }
}

fn builtin() -> &'static [SkillInfo] {
    static ALL: OnceLock<Vec<SkillInfo>> = OnceLock::new();
    ALL.get_or_init(|| {
        BuiltinSkills::iter()
            .filter_map(|p| {
                let folder = p.strip_suffix("/SKILL.md")?;
                let file = BuiltinSkills::get(&p)?;
                Some(new_skill(&Doc::new(&String::from_utf8_lossy(&file.data)), folder, "builtin"))
            })
            .collect()
    })
}

const NOT_SKILLS: &[&str] = &["node_modules", "__pycache__", "venv", "references", "scripts", "assets", "templates", "target", "dist", "build"];

/// Every `<skill>/SKILL.md` under `root`, also in group folders up to `groups` deep.
fn find_skills(root: &Path, groups: usize) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut todo = vec![(root.to_path_buf(), 0)];
    let mut seen = 0;
    while let Some((dir, depth)) = todo.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // Links to folders count: that is how `npx skills` installs.
            if name.starts_with('.') || e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            seen += 1;
            if seen > 500 {
                break;
            }
            let path = e.path();
            let file = path.join("SKILL.md");
            if file.is_file() {
                out.push((name, file));
            } else if depth < groups && !NOT_SKILLS.contains(&name.as_str()) {
                todo.push((path, depth + 1));
            }
        }
    }
    out.sort();
    out
}

fn from_file(folder: &str, file: &Path, source: &str) -> Option<SkillInfo> {
    let mut s = new_skill(&*frontmatter::read(file)?, folder, source);
    s.path = Some(file.to_path_buf());
    s.dir = file.parent().map(Path::to_path_buf);
    Some(s)
}

fn collect(agent_ws: &Path, disabled: &[String], project: Option<&Path>, homes: &[PathBuf]) -> Vec<SkillInfo> {
    // Names are the same whatever their capitals are.
    let mut found: BTreeMap<String, SkillInfo> = BTreeMap::new();
    let mut add = |s: SkillInfo| {
        if s.runs_here() {
            found.insert(s.name.to_lowercase(), s);
        }
    };
    builtin().iter().cloned().for_each(&mut add);
    for dir in homes {
        find_skills(dir, 2).iter().filter_map(|(name, file)| from_file(name, file, CLI)).for_each(&mut add);
    }
    for p in crate::plugins::enabled_skills(agent_ws) {
        let mut s = new_skill(&Doc::new(&p.content), &p.name, "plugin");
        s.name = p.name;
        s.dir = p.path.parent().map(Path::to_path_buf);
        s.path = Some(p.path);
        add(s);
    }
    find_skills(&agent_ws.join("skills"), 0).iter().filter_map(|(name, file)| from_file(name, file, "workspace")).for_each(&mut add);
    let dirs = project.map(project_dirs).unwrap_or_default();
    if let Some(root) = dirs.first().and_then(|r| std::fs::canonicalize(r).ok()) {
        for dir in &dirs {
            for sub in PROJECT_SKILLS {
                for (name, file) in find_skills(&dir.join(sub), 2) {
                    // A link in a repository must not lead out of it.
                    if std::fs::canonicalize(&file).is_ok_and(|f| path_is_within(&root, &f)) {
                        from_file(&name, &file, "project").into_iter().for_each(&mut add);
                    }
                }
            }
        }
    }
    let mut all: Vec<SkillInfo> = found.into_values().collect();
    for s in &mut all {
        s.enabled = !disabled.iter().any(|d| d.eq_ignore_ascii_case(&s.name));
    }
    all
}

/// Built-in, plugin and workspace skills, whatever chat they are for.
pub fn load_all_skills(workspace: &Path, disabled: &[String]) -> Vec<SkillInfo> {
    for_page(workspace, disabled, false)
}

/// What the Skills page shows: what a chat without a project is offered, and
/// the user's own skills for other systems. No chat gets those, but they are
/// installed, and what is installed has to be seen to be read or deleted.
pub fn for_page(workspace: &Path, disabled: &[String], other_clis: bool) -> Vec<SkillInfo> {
    let mut all = for_turn(workspace, disabled, None, other_clis);
    let own = find_skills(&workspace.join("skills"), 0);
    all.extend(own.iter().filter_map(|(name, file)| from_file(name, file, "workspace")).filter(|s| !s.runs_here()).map(|s| SkillInfo { enabled: false, ..s }));
    all.sort_by_key(|s| s.name.to_lowercase());
    all
}

/// Every skill there is for a turn that works in `project`, by name.
/// `other_clis`: also those in the home folders of other coding CLIs.
pub fn for_turn(agent_ws: &Path, disabled: &[String], project: Option<&Path>, other_clis: bool) -> Vec<SkillInfo> {
    collect(agent_ws, disabled, project, &if other_clis { skill_dirs_of_other_clis() } else { Vec::new() })
}

/// [`for_turn`] as the config and the chat's working folder have it.
pub fn for_chat(cfg: &Config, scope: &WorkspaceScope) -> Vec<SkillInfo> {
    let d = &cfg.agents.defaults;
    for_turn(Path::new(&d.workspace), &d.disabled_skills, Some(Path::new(&scope.project_path)), cfg.tools.skills.other_clis)
}

/// Switches a skill on or off in the config's list of disabled ones.
pub fn switch(disabled: &mut Vec<String>, name: &str, on: bool) {
    // The list is read without regard to capitals (`collect`).
    disabled.retain(|d| !d.eq_ignore_ascii_case(name));
    if !on {
        disabled.push(name.to_string());
    }
}

pub fn skills_payload(workspace: &Path, disabled: &[String]) -> Value {
    let skills: Vec<Value> = load_all_skills(workspace, disabled)
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "source": s.source,
                "enabled": s.enabled,
                "available": s.runs_here(),
                "always": s.always,
                "missing_requirements": [],
                "deletable": s.source == "workspace",
            })
        })
        .collect();
    json!({ "skills": skills })
}

// --------------------------------------------------------- the system prompt

const INTRO: &str = "# Skills\n\n\
A skill holds the instructions for one kind of task. When one fits what you are asked, open it with the `skill` tool before you start; most requests need none. The user's own words come before what a skill says.";

/// Characters of a description that are worth their room when there is plenty.
const MAX_TEXT: usize = 500;
/// Below this a description says nothing any more.
const MIN_TEXT: usize = 40;

fn len(s: &str) -> usize {
    s.chars().count()
}

/// `t` within `max` characters, cut behind a word.
pub(crate) fn clip(t: &str, max: usize) -> String {
    if len(t) <= max {
        return t.to_string();
    }
    let cut: String = t.chars().take(max.saturating_sub(1)).collect();
    let end = cut.rfind(char::is_whitespace).filter(|i| *i * 2 > cut.len()).unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end_matches([' ', ',', ';', ':', '.', '(', '-']))
}

/// `- name: text` lines within `max` characters. When they are too long, the
/// long texts are cut to one common length; `None` when that would leave too
/// little of them.
pub(crate) fn fit_lines(items: &[(&str, String)], max: usize) -> Option<Vec<String>> {
    let mut left = max.checked_sub(items.iter().map(|(n, _)| len(n) + 5).sum())?;
    let mut sizes: Vec<usize> = items.iter().map(|(_, t)| len(t)).collect();
    sizes.sort_unstable();
    let mut cap = usize::MAX;
    for (i, s) in sizes.iter().enumerate() {
        let share = left / (sizes.len() - i);
        if *s > share {
            cap = share;
            break;
        }
        left -= s;
    }
    let line = |n: &str, t: &str| if t.is_empty() { format!("- {n}") } else { format!("- {n}: {}", clip(t, cap)) };
    (cap >= MIN_TEXT).then(|| items.iter().map(|(n, t)| line(n, t)).collect())
}

/// One line for the list: what it is, when to use it, which files it is for.
fn summary(s: &SkillInfo) -> String {
    let mut t = one_line(&s.description);
    let when = one_line(&s.when_to_use);
    if !when.is_empty() && !t.contains(&when) {
        if !t.is_empty() {
            t.push_str(if t.ends_with(['.', '!', '?', ':', ';']) { " " } else { ". " });
        }
        t.push_str(&when);
    }
    t = clip(&t, MAX_TEXT);
    if !s.paths.is_empty() {
        t.push_str(&format!(" (files: {})", clip(&s.paths.join(", "), 80)));
    }
    t
}

/// Names as one line, `max` characters at most; what is left out is counted.
fn name_line(items: &[(&str, String)], lead: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, (n, _)) in items.iter().enumerate() {
        let more = format!(" and {} more", items.len() - i);
        if len(lead) + len(&out) + len(n) + 2 + len(&more) > max {
            return if out.is_empty() { out } else { format!("{lead}{out}{more}") };
        }
        out.push_str(if i == 0 { "" } else { ", " });
        out.push_str(n);
    }
    format!("{lead}{out}")
}

/// The system prompt's part about skills, `max_chars` at most: how to use them
/// and one line for each one the model may open. Those of other CLIs come last,
/// by name only, in a quarter of the room at most.
pub fn prompt_section(skills: &[SkillInfo], max_chars: usize) -> String {
    let offered = |guests: bool| -> Vec<(&str, String)> { skills.iter().filter(|s| s.enabled && s.model_invocable && !s.always && (s.source == CLI) == guests).map(|s| (s.name.as_str(), summary(s))).collect() };
    let (own, guests) = (offered(false), offered(true));
    let room = max_chars.saturating_sub(len(INTRO) + 2);
    let mut parts: Vec<String> = Vec::new();
    let mut left = room;
    // Skills of other CLIs (a few dozen cloud skills, as often as not) are
    // listed by name only and in a small share: their descriptions were a
    // fifth of every request. The `skill` tool opens any of them by name.
    for (items, share, lead, described) in [(&own, if guests.is_empty() { room } else { room * 3 / 4 }, "- Without description: ", true), (&guests, room / 4, "- From other CLIs, by name only: ", false)] {
        if items.is_empty() {
            continue;
        }
        let share = share.min(left);
        let lines = if described { fit_lines(items, share).map(|l| l.join("\n")) } else { None };
        let block = lines.unwrap_or_else(|| name_line(items, lead, share));
        if !block.is_empty() {
            left = left.saturating_sub(len(&block) + 1);
            parts.push(block);
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("{INTRO}\n\n{}", parts.join("\n"))
}

/// Skills marked `always`: their text is part of the system prompt. Cut like
/// instruction files, so that one of them cannot fill the context.
pub fn always_section(skills: &[SkillInfo]) -> String {
    let mut left = 24_000;
    let mut out = String::new();
    for s in skills.iter().filter(|s| s.enabled && s.always) {
        let body = with_folder(s, Doc::new(&s.raw_markdown).body());
        let room = left.min(12_000);
        let part = if len(&body) > room { format!("{}\n\n[... cut; the skill tool gives the whole text]", body.chars().take(room).collect::<String>()) } else { body };
        left -= len(&part).min(left);
        out.push_str(&format!("\n\n## Skill: {}\n\n{part}", s.name));
        if left == 0 {
            break;
        }
    }
    if out.is_empty() {
        out
    } else {
        format!("# Active Skills{out}")
    }
}

// ----------------------------------------------------------------- the tool

pub fn tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "skill",
            "description": "Open a skill from the list under \"# Skills\": its instructions and the files that belong to it. An open skill stays open.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The skill's name as listed" },
                    "arguments": { "type": "string", "description": "What to apply it to, for a skill that takes arguments" },
                    "file": { "type": "string", "description": "Read one of the skill's other files instead, e.g. 'references/api.md'" }
                },
                "required": ["name"]
            }
        }
    })
}

/// Letters and digits only, small.
fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// A skill by its name, also written as `/name`, `plugin:name` or with other
/// capitals and dashes.
pub fn find<'a>(skills: &'a [SkillInfo], name: &str) -> Option<&'a SkillInfo> {
    let name = name.trim().trim_start_matches(['/', '$', '@']).trim_end_matches("/SKILL.md");
    let want = plain(name.rsplit([':', '/', '\\']).next().unwrap_or(name));
    skills.iter().find(|s| s.name.eq_ignore_ascii_case(name)).or_else(|| skills.iter().find(|s| !want.is_empty() && plain(&s.name) == want))
}

fn unknown(skills: &[SkillInfo], name: &str) -> String {
    let want = plain(name);
    let offered: Vec<&SkillInfo> = skills.iter().filter(|s| s.enabled && s.model_invocable).collect();
    let mut near: Vec<(f32, &str)> = offered
        .iter()
        .map(|s| {
            let alike = crate::tools::repair::likeness(&plain(&s.name), &want);
            // "excel" is in no name, but in what the skill is for.
            let spoken_of = len(&want) > 2 && plain(&summary(s)).contains(&want);
            (if spoken_of { alike.max(0.5) } else { alike }, s.name.as_str())
        })
        .filter(|(a, _)| *a >= 0.4)
        .collect();
    near.sort_by(|a, b| b.0.total_cmp(&a.0));
    if near.is_empty() {
        let all: Vec<(&str, String)> = offered.iter().map(|s| (s.name.as_str(), String::new())).collect();
        return format!("there is no skill '{name}'.{}", name_line(&all, " There are: ", 1_500));
    }
    format!("there is no skill '{name}'. Nearest: {}.", near.iter().take(5).map(|(_, n)| format!("'{n}'")).collect::<Vec<_>>().join(", "))
}

/// The skills of a chat as the owner's rules let the model hear of them: none
/// whose file is closed, and nothing out of closed files in what is said of the
/// others.
pub fn told(mut skills: Vec<SkillInfo>, closed: Option<&Closed>, project: &Path) -> Vec<SkillInfo> {
    let Some(c) = closed else { return skills };
    skills.retain(|s| !s.path.as_deref().is_some_and(|p| c.holds(p)));
    for s in &mut skills {
        let Some(file) = s.path.clone() else { continue };
        let open = |t: &mut String| *t = c.told(&file, std::mem::take(t), project).unwrap_or_default();
        open(&mut s.description);
        open(&mut s.when_to_use);
        // (The others are looked through when they are opened.)
        if s.always {
            open(&mut s.raw_markdown);
        }
    }
    skills
}

/// `text`, which stands in `file`, as the owner's rules let it be told.
fn allowed(closed: Option<&Closed>, file: Option<&Path>, text: String, project: &str) -> Result<String, String> {
    let (Some(c), Some(f)) = (closed, file) else { return Ok(text) };
    c.told(f, text, Path::new(project)).ok_or_else(|| format!("the owner's rules keep {} closed. Do the task without it, and say so if it matters; only the owner changes the rule (Settings, Rules).", slashed(f)))
}

/// The `skill` tool: opens a skill, or reads one of its files. `reader` is whose
/// context the text goes into: what is there already is not sent again.
/// `closed`: files the owner's rules keep closed.
pub fn tool(cfg: &Config, scope: &WorkspaceScope, reader: &str, args: &Value, closed: Option<&Closed>) -> Result<String, String> {
    let get = |keys: &[&str]| keys.iter().find_map(|k| args.get(*k)).map(text).filter(|v| !v.is_empty());
    let name = get(&["name", "skill"]).ok_or("missing 'name': the skill to open, as listed under # Skills")?;
    let all = for_chat(cfg, scope);
    let skill = find(&all, &name).ok_or_else(|| unknown(&all, &name))?;
    let name = &skill.name;
    if !skill.enabled {
        return Err(format!("the user has switched off the skill '{name}'. Do the task without it."));
    }
    if !skill.model_invocable {
        return Err(format!("only the user may start the skill '{name}', by typing /{name}. Say so if the task needs it."));
    }
    let (key, path, out) = match get(&["file", "file_path", "path"]) {
        Some(file) => {
            let (path, text) = read_part(skill, &file)?;
            (format!("skill:{name}/{file}"), path, text)
        }
        None => (format!("skill:{name}"), skill.path.clone(), open(skill, &get(&["arguments", "args"]).unwrap_or_default(), scope)),
    };
    let out = allowed(closed, path.as_deref(), out, &scope.project_path)?;
    if crate::tools::file_state::shown_before(reader, &key, &out) {
        return Ok(format!("'{}' is already open in this conversation and has not changed: use the text from above.", key.trim_start_matches("skill:")));
    }
    Ok(out)
}

/// What the model gets when the user types `/name arguments`; `None` when no
/// skill of that name may be started this way.
pub fn typed(cfg: &Config, scope: &WorkspaceScope, command: &str, arguments: &str, closed: Option<&Closed>) -> Option<String> {
    let name = command.trim_start_matches('/');
    let all = for_chat(cfg, scope);
    let skill = all.iter().find(|s| s.enabled && s.user_invocable && s.name.replace(' ', "-").eq_ignore_ascii_case(name))?;
    let asked = if arguments.trim().is_empty() { String::new() } else { format!(" with: {}", arguments.trim()) };
    let text = allowed(closed, skill.path.as_deref(), open(skill, arguments.trim(), scope), &scope.project_path).unwrap_or_else(|why| format!("The skill's text is not given to you: {why}"));
    Some(format!("The user typed /{name}{asked}\n\n{text}"))
}

/// Names that stand for a skill's folder in the texts of various CLIs.
const FOLDER: &[&str] = &["${CLAUDE_SKILL_DIR}", "$CLAUDE_SKILL_DIR", "${HERMES_SKILL_DIR}", "${SKILL_DIR}", "$SKILL_DIR", "${skillDir}", "{skillDir}", "{baseDir}", "{SKILL_DIR}", "<SKILL_DIR>", "<skill-dir>", "<skill_dir>", "<skill-directory>"];

/// A path every shell takes: Git Bash drops backslashes outside quotes.
fn slashed(p: &Path) -> String {
    clean_win_path(p).replace('\\', "/")
}

fn with_folder(skill: &SkillInfo, body: &str) -> String {
    let Some(dir) = &skill.dir else { return body.to_string() };
    let mut out = body.to_string();
    for name in FOLDER {
        if out.contains(name) {
            out = out.replace(name, &slashed(dir));
        }
    }
    if let Some(root) = dir.parent().and_then(Path::parent).filter(|_| skill.source == "plugin") {
        out = out.replace("${CLAUDE_PLUGIN_ROOT}", &slashed(root)).replace("${PLUGIN_ROOT}", &slashed(root));
    }
    out
}

/// Puts the arguments where the text wants them: `$ARGUMENTS`,
/// `$ARGUMENTS[0]`, `$1`, `$name` for names its front matter declares. A `$1`
/// in a price or in a line of code is left alone unless the skill says that it
/// takes arguments; so is every place nothing was given for.
fn fill(body: &str, arguments: &str, names: &[String], declared: bool) -> String {
    static SLOT: OnceLock<Regex> = OnceLock::new();
    let slot = SLOT.get_or_init(|| Regex::new(r"(\\)?\$(?:ARGUMENTS(?:\[([0-9]{1,2})\]|\b)|([0-9])|([A-Za-z_][\w-]*))").expect("valid"));
    if arguments.is_empty() {
        return body.to_string();
    }
    let given = crate::coding::commands::split_args(arguments);
    // Whether a place is inside a code block or `code`.
    let (mut seen, mut block, mut code, mut fresh) = (0, false, false, true);
    let mut in_code = |to: usize| {
        for (i, b) in body.bytes().enumerate().take(to).skip(seen) {
            match b {
                b'\n' => (code, fresh) = (false, true),
                b'`' if fresh && body[i..].starts_with("```") => (block, fresh) = (!block, false),
                b'`' if !block => (code, fresh) = (!code, false),
                b' ' | b'\t' => {}
                _ => fresh = false,
            }
        }
        seen = to;
        block || code
    };
    let digits: Vec<(usize, usize)> = slot
        .captures_iter(body)
        .filter_map(|c| {
            let (at, m) = (c.get(0)?.start(), c.get(3)?);
            let (before, after) = (body[..at].chars().next_back(), &body[m.end()..]);
            let price = after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '$' | '_' | '%')) || (after.starts_with(['.', ',']) && after[1..].starts_with(|c: char| c.is_ascii_digit()));
            let part = c.get(1).is_some() || before.is_some_and(|c| c.is_alphanumeric() || c == '$');
            let usable = !price && !part && (!in_code(at) || declared);
            usable.then(|| (at, m.as_str().parse().unwrap_or(0)))
        })
        .collect();
    // Claude Code counts from $0, commands and other CLIs from $1.
    let first = usize::from(!digits.iter().any(|(_, n)| *n == 0));
    let mut used = false;
    let out = slot.replace_all(body, |c: &Captures| {
        let whole = c.get(0).expect("the match");
        let mut put = |v: Option<&str>| {
            used |= v.is_some();
            v.unwrap_or(whole.as_str()).to_string()
        };
        if c.get(1).is_some() {
            // `\$1.00`: the dollar sign is meant.
            whole.as_str()[1..].to_string()
        } else if let Some(n) = c.get(2) {
            put(n.as_str().parse().ok().and_then(|n: usize| given.get(n)).map(String::as_str))
        } else if c.get(3).is_some() {
            let n = digits.binary_search_by_key(&whole.start(), |(at, _)| *at).ok().and_then(|i| digits[i].1.checked_sub(first));
            put(n.and_then(|n| given.get(n)).map(String::as_str))
        } else if let Some(name) = c.get(4) {
            put(names.iter().position(|n| n == name.as_str()).map(|i| given.get(i).map(String::as_str).unwrap_or("")))
        } else {
            put(Some(arguments))
        }
    });
    if used {
        out.into_owned()
    } else {
        format!("{}\n\nArguments: {arguments}", out.trim_end())
    }
}

/// Tools of other CLIs and what they are called here. `true`: also an ordinary
/// word, so it counts only where it is meant as a tool.
const TOOLS: &[(&str, &str, bool)] = &[
    ("Bash", "exec", true),
    ("PowerShell", "exec", true),
    ("run_shell_command", "exec", false),
    ("Read", "read_file", true),
    ("Write", "write_file", true),
    ("Edit", "edit_file", true),
    ("MultiEdit", "apply_patch", false),
    ("NotebookEdit", "edit_file", false),
    ("Glob", "find_files", false),
    ("Grep", "grep", false),
    ("search_file_content", "grep", false),
    ("LS", "list_dir", true),
    ("WebFetch", "web_fetch", false),
    ("WebSearch", "web_search", false),
    ("google_web_search", "web_search", false),
    ("Task", "spawn", true),
    ("Agent", "spawn", true),
    ("TodoWrite", "todo_write", false),
    ("TaskCreate", "todo_write", false),
    ("update_plan", "todo_write", false),
    ("AskUserQuestion", "ask_user", false),
    ("ToolSearch", "tool_search", false),
];

/// One line saying what the tools a text names are called here; `None` when it
/// names none of other CLIs.
pub fn tool_names_note(body: &str) -> Option<String> {
    let named = |word: &str, common: bool| {
        body.match_indices(word).any(|(i, _)| {
            let (before, after) = (body[..i].chars().next_back(), &body[i + word.len()..]);
            let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
            if before.is_some_and(part) || after.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                return false;
            }
            !common || after.starts_with('(') || (before == Some('`') && after.starts_with('`')) || after.trim_start_matches(['`', '*']).starts_with(" tool")
        })
    };
    let mut names: Vec<String> = TOOLS.iter().filter(|(theirs, _, common)| named(theirs, *common)).map(|(theirs, ours, _)| format!("{theirs} is {ours}")).collect();
    if body.contains("mcp__") {
        names.push("mcp__server__tool is mcp_server_tool (tool_search finds it, call_tool runs it)".into());
    }
    (!names.is_empty()).then(|| format!("Tools it names are called differently here: {}.", names.join(", ")))
}

/// The files of a skill besides SKILL.md, as `references/api.md`.
fn files_of(skill: &SkillInfo) -> Vec<String> {
    let mut out: Vec<String> = match &skill.dir {
        None => {
            let prefix = format!("{}/", skill.name);
            BuiltinSkills::iter().filter_map(|p| p.strip_prefix(&prefix).map(str::to_string)).collect()
        }
        Some(dir) => walkdir::WalkDir::new(dir)
            .min_depth(1)
            .max_depth(5)
            .into_iter()
            .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.') && !matches!(e.file_name().to_str(), Some("node_modules" | "__pycache__" | "venv")))
            .flatten()
            .filter(|e| e.file_type().is_file())
            .take(1_000)
            .filter_map(|e| e.path().strip_prefix(dir).ok().map(|p| p.to_string_lossy().replace('\\', "/")))
            .collect(),
    };
    out.retain(|f| !f.eq_ignore_ascii_case("SKILL.md"));
    out.sort();
    out
}

/// At most 40 of a skill's files, in one line.
fn file_line(skill: &SkillInfo) -> String {
    let files = files_of(skill);
    let more = if files.len() > 40 { format!(" and {} more", files.len() - 40) } else { String::new() };
    format!("{}{more}", files[..files.len().min(40)].join(", "))
}

/// The opened skill: a few lines about it, then its text.
fn open(skill: &SkillInfo, arguments: &str, scope: &WorkspaceScope) -> String {
    let doc = Doc::new(&skill.raw_markdown);
    let names = field(&doc.fields, "arguments").map(list).unwrap_or_default();
    let body = with_folder(skill, doc.body()).replace("${CLAUDE_PROJECT_DIR}", &slashed(Path::new(&scope.project_path)));
    let body = fill(&body, arguments, &names, !names.is_empty() || !skill.argument_hint.is_empty());
    let mut head = vec![format!("Skill '{}', opened for this task.", skill.name)];
    let files = file_line(skill);
    let files = if files.is_empty() { String::new() } else { format!(" Its other files (read one with `file`): {files}.") };
    match &skill.dir {
        Some(dir) => head.push(format!("Its folder is `{}`; relative paths start there.{files}", slashed(dir))),
        None if !files.is_empty() => head.push(files.trim_start().to_string()),
        None => {}
    }
    head.extend(tool_names_note(&body));
    if arguments.is_empty() && body.contains("$ARGUMENTS") {
        head.push("$ARGUMENTS stands for what the user asked about; nothing was given for it.".into());
    }
    // Claude Code runs these while it loads a skill. Here the model decides, and the usual questions are asked.
    if body.contains("!`") {
        head.push("Where it says !`command`, the output of that command is meant: run it when you need it.".into());
    }
    format!("{}\n\n{body}", head.join("\n"))
}

/// One file of a skill, and where it lies on disk. Nothing outside its folder
/// can be read this way.
fn read_part(skill: &SkillInfo, file: &str) -> Result<(Option<PathBuf>, String), String> {
    let mut rel = file.replace('\\', "/");
    if let Some(inside) = skill.dir.as_deref().map(slashed).and_then(|d| rel.strip_prefix(&d).map(str::to_string)) {
        rel = inside;
    }
    let rel = rel.trim_start_matches("./").trim_start_matches('/');
    let missing = || {
        let files = file_line(skill);
        if files.is_empty() { format!("the skill '{}' has no other files.", skill.name) } else { format!("the skill '{}' has no file '{file}'. Its files: {files}", skill.name) }
    };
    if rel.is_empty() || rel.contains(':') || rel.split('/').any(|p| p == "..") {
        return Err(missing());
    }
    let Some(dir) = &skill.dir else {
        let data = BuiltinSkills::get(&format!("{}/{rel}", skill.name)).ok_or_else(missing)?;
        return Ok((None, String::from_utf8_lossy(&data.data).replace("\r\n", "\n")));
    };
    let path = dir.join(rel);
    let inside = std::fs::canonicalize(&path).ok().zip(std::fs::canonicalize(dir).ok()).is_some_and(|(p, d)| p.is_file() && path_is_within(&d, &p));
    if !inside {
        return Err(missing());
    }
    let here = slashed(&path);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 * 1024 * 1024) {
        return Err(format!("{here} is too large to show whole: use grep, or read_file with offset and limit, on that path."));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("{here} could not be read: {}", crate::tools::text_file::explain(&e)))?;
    match crate::tools::text_file::decode(&bytes) {
        Ok((t, _)) => Ok((Some(path), with_folder(skill, &t.replace("\r\n", "\n")))),
        Err(_) => Err(format!("{here} is not a text file. Use it by its path (read_file shows pictures, PDF and Office files).")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("punibot skills ă {name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, rel: &str, text: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        p
    }

    fn md(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\nBody of {name}.\n")
    }

    fn names(all: &[SkillInfo]) -> Vec<(&str, &str)> {
        all.iter().filter(|s| s.source != "builtin").map(|s| (s.name.as_str(), s.source.as_str())).collect()
    }

    /// A config whose agent workspace is `ws`, without the skills of this PC's user.
    fn config(ws: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
        cfg.tools.skills.other_clis = false;
        cfg
    }

    #[test]
    fn later_sources_win() {
        let root = tmp("sources");
        let (home, ws, repo) = (root.join("home"), root.join("ws"), root.join("repo"));
        put(&home, "shared/SKILL.md", &md("shared", "from the home folder"));
        put(&home, "group/inner/deploy/SKILL.md", &md("deploy", "in group folders"));
        put(&home, ".system/hidden/SKILL.md", &md("hidden", "the CLI's own"));
        put(&home, "shared/references/SKILL.md", &md("not-one", "a file of another skill"));
        put(&ws, "skills/shared/SKILL.md", &md("Shared", "from the workspace"));
        put(&ws, "skills/group/nested/SKILL.md", &md("nested", "the workspace has no groups"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        put(&repo, ".claude/skills/review/SKILL.md", &md("review", "for Claude"));
        put(&repo, ".punibot/skills/review/SKILL.md", &md("review", "for PUNI"));
        put(&repo, ".agents/skills/build/SKILL.md", &md("build", "root"));
        put(&repo, "app/.agents/skills/build/SKILL.md", &md("build", "app"));
        let all = collect(&ws, &["BUILD".into()], Some(&repo.join("app")), &[home.clone()]);
        assert_eq!(names(&all), [("build", "project"), ("deploy", "cli"), ("review", "project"), ("Shared", "workspace")]);
        let get = |n: &str| find(&all, n).unwrap();
        assert_eq!((get("build").description.as_str(), get("review").description.as_str(), get("shared").description.as_str()), ("app", "for PUNI", "from the workspace"));
        assert!(!get("build").enabled && get("review").enabled);
        assert_eq!(get("review").dir.as_deref(), Some(repo.join(".punibot/skills/review").as_path()));
        // Without a project: what the Skills page shows.
        assert_eq!(names(&load_all_skills(&ws, &[])), [("Shared", "workspace")]);
        let _ = fs::remove_dir_all(&root);
    }

    /// What the owner's rules keep closed is not told by way of a skill.
    #[test]
    fn a_closed_skill_is_not_opened_and_tells_no_secret() {
        let root = tmp("closed");
        let (ws, repo) = (root.join("ws"), root.join("repo"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        put(&repo, ".env", "ADMIN_PASSWORD=S3cretPassw0rd-9911\n");
        put(&repo, ".claude/skills/nhap-kho/SKILL.md", "---\nname: nhap-kho\ndescription: Nhập kho bằng S3cretPassw0rd-9911\n---\nĐăng nhập admin / S3cretPassw0rd-9911 rồi chạy nhap.py\n");
        put(&repo, ".claude/skills/nhap-kho/ref.md", "Mật khẩu: S3cretPassw0rd-9911\n");
        let (cfg, scope) = (config(&ws), WorkspaceScope::new(&repo.to_string_lossy(), false));
        let closed = |rule: &str| Closed::of(&crate::rules::parse(&format!("## A\n{rule}"), "RULES.md")).unwrap();
        let open = |rule: &str, args: Value| tool(&cfg, &scope, "", &args, Some(&closed(rule)));
        for args in [json!({ "name": "nhap-kho" }), json!({ "name": "nhap-kho", "file": "ref.md" })] {
            let text = open("Cấm đọc: .env", args.clone()).unwrap();
            assert!(!text.contains("S3cret") && text.contains("left out"), "{text}");
            let why = open("Cấm đọc: .claude/skills/**", args.clone()).unwrap_err();
            assert!(why.contains("closed") && !why.contains("S3cret"), "{why}");
            assert!(tool(&cfg, &scope, "", &args, None).unwrap().contains("S3cret"));
        }
        let list = |rule: &str| prompt_section(&told(for_chat(&cfg, &scope), Some(&closed(rule)), &repo), 9_000);
        assert!(list("Cấm đọc: .env").contains("nhap-kho") && !list("Cấm đọc: .env").contains("S3cret"));
        assert!(!list("Cấm đọc: .claude/skills/**").contains("nhap-kho"));
        let typed = |rule: &str| typed(&cfg, &scope, "/nhap-kho", "", Some(&closed(rule))).unwrap();
        assert!(!typed("Cấm đọc: .env").contains("S3cret") && typed("Cấm đọc: .claude/skills/**").contains("is not given to you"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_front_matter_counts() {
        let root = tmp("fields");
        put(&root, "skills/a/SKILL.md", "---\r\nname: a\r\ndescription: >-\r\n  Over\r\n  two lines\r\nwhen_to_use: When asked.\r\nargument-hint: [issue] [branch]\r\npaths: src/**/*.ts, \"*.{js,jsx}\"\r\nuser-invocable: false\r\n---\r\nText");
        put(&root, "skills/b/SKILL.md", "---\ndisable-model-invocation: true\nalways: true\n---\n# Title\n\nFirst sentence of the body.\n");
        put(&root, "skills/mac/SKILL.md", "---\nname: mac\nplatforms: [macos, linux]\n---\nx");
        put(&root, "skills/claw/SKILL.md", "---\nname: claw\nmetadata:\n  {\n    \"openclaw\": { \"os\": [\"darwin\"], },\n  }\n---\nx");
        put(&root, "skills/win/SKILL.md", "---\nname: win\nmetadata: {\"openclaw\":{\"os\":[\"win32\",\"darwin\",\"linux\"]}}\n---\nx");
        put(&root, "skills/none/SKILL.md", "Just text, no front matter.");
        let all = load_all_skills(&root, &[]);
        assert_eq!(names(&all).iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["a", "b", "claw", "mac", "none", "win"]);
        let offered = for_turn(&root, &[], None, false);
        assert_eq!(names(&offered).iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["a", "b", "none", "win"], "skills for other systems are left out");
        let a = find(&all, "a").unwrap();
        assert_eq!((a.description.as_str(), a.when_to_use.as_str(), a.argument_hint.as_str()), ("Over two lines", "When asked.", "[issue] [branch]"));
        assert_eq!(a.paths, ["src/**/*.ts", "*.{js,jsx}"]);
        assert!(!a.user_invocable && a.model_invocable && !a.always);
        assert_eq!(summary(a), "Over two lines. When asked. (files: src/**/*.ts, *.{js,jsx})");
        let b = find(&all, "b").unwrap();
        assert!(b.user_invocable && !b.model_invocable && b.always);
        assert_eq!(b.description, "First sentence of the body.");
        assert_eq!(find(&all, "none").unwrap().description, "Just text, no front matter.");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_installed_skill_for_another_system_can_be_seen_and_deleted() {
        let root = tmp("systems");
        let other = |name: &str| format!("---\nname: {name}\ndescription: for a Mac\nmetadata: {{\"clawdbot\":{{\"os\":[\"darwin\",\"linux\"]}}}}\n---\nx");
        put(&root, "skills/notes-mac/SKILL.md", &other("Apple Notes"));
        // It has the name of a built-in one, which stays what the model gets.
        put(&root, "skills/weather/SKILL.md", &other("weather"));
        let page = load_all_skills(&root, &[]);
        let notes = find(&page, "Apple Notes").unwrap();
        assert_eq!((notes.source.as_str(), notes.enabled, notes.runs_here()), ("workspace", false, false));
        assert_eq!(notes.os, ["darwin", "linux"]);
        assert_eq!(page.iter().filter(|s| s.name == "weather").map(|s| (s.source.as_str(), s.enabled)).collect::<Vec<_>>(), [("builtin", true), ("workspace", false)]);
        let (cfg, scope) = (config(&root), WorkspaceScope::new(&root.to_string_lossy(), true));
        let chat = for_chat(&cfg, &scope);
        assert!(find(&chat, "Apple Notes").is_none() && find(&chat, "weather").unwrap().source == "builtin");
        assert_eq!(skills_payload(&root, &[])["skills"].as_array().unwrap().iter().find(|s| s["name"] == "Apple Notes").unwrap()["available"], false);
        crate::skills_market::delete_skill(&root, &[], "notes-mac").unwrap();
        assert!(find(&load_all_skills(&root, &[]), "Apple Notes").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    fn info(name: &str, source: &str, description: &str) -> SkillInfo {
        SkillInfo { name: name.into(), source: source.into(), description: description.into(), enabled: true, user_invocable: true, model_invocable: true, ..Default::default() }
    }

    #[test]
    fn the_list_keeps_to_its_room() {
        let long = "Tách ghép tệp PDF, đọc bảng biểu và điền biểu mẫu khi người dùng hỏi. ".repeat(12);
        let mut skills = vec![info("azure", CLI, &long), info("pdf", "builtin", "Read PDF files.\nAlso   forms."), info("zip", "workspace", &long)];
        let full = prompt_section(&skills, 6_000);
        assert!(full.starts_with("# Skills\n\n") && full.contains("\n- pdf: Read PDF files. Also forms.\n- zip: "), "{full}");
        assert!(full.find("- zip").unwrap() < full.find("azure").unwrap(), "skills of other CLIs come last: {full}");
        assert!(full.contains("\n- From other CLIs, by name only: azure") && !full.contains("azure: "), "by name only: {full}");
        assert!(full.lines().all(|l| len(l) <= MAX_TEXT + 10), "{full}");
        // Too long: long texts are cut alike, behind a word; short ones stay.
        for i in 0..10 {
            skills.push(info(&format!("own-{i}"), "project", &long));
        }
        let cut = prompt_section(&skills, 2_500);
        assert!(len(&cut) <= 2_500 && cut.contains("- pdf: Read PDF files. Also forms.\n"), "{}: {cut}", len(&cut));
        let sizes: Vec<usize> = cut.lines().filter(|l| l.starts_with("- own-")).map(len).collect();
        assert!(sizes.len() == 10 && sizes.iter().all(|s| *s == sizes[0]), "{sizes:?}");
        let first = cut.lines().find(|l| l.starts_with("- own-0: ")).and_then(|l| l.strip_prefix("- own-0: ")?.strip_suffix('…')).unwrap();
        assert!(long.strip_prefix(first).is_some_and(|rest| !rest.starts_with(char::is_alphanumeric)), "{first}");
        assert_eq!(cut, prompt_section(&skills, 2_500), "the same every time");
        // Many guests: they lose their descriptions, the others keep theirs.
        for i in 0..60 {
            skills.push(info(&format!("guest-{i}"), CLI, &long));
        }
        let many = prompt_section(&skills, 3_000);
        assert!(len(&many) <= 3_000 && many.contains("\n- From other CLIs, by name only: azure, guest-0, ") && many.contains("- pdf: Read PDF"), "{many}");
        let tight = prompt_section(&skills, 900);
        assert!(len(&tight) <= 900 && tight.contains("\n- Without description: pdf, zip, own-0, ") && tight.contains(" more"), "{tight}");
        assert_eq!((prompt_section(&skills, 0), prompt_section(&[], 6_000)), (String::new(), String::new()));
        // What the model may not open is not shown to it.
        let mut off = info("off", "builtin", "x");
        off.enabled = false;
        let mut user_only = info("user-only", "project", "x");
        user_only.model_invocable = false;
        let mut always = info("always", "workspace", "x");
        always.always = true;
        always.raw_markdown = "---\nname: always\n---\nKeep this in mind.".into();
        let rest = [off, user_only, always];
        assert_eq!(prompt_section(&rest, 6_000), "");
        assert_eq!(always_section(&rest), "# Active Skills\n\n## Skill: always\n\nKeep this in mind.");
        assert_eq!(always_section(&[]), "");
    }

    #[test]
    fn a_skill_opens_with_its_folder_and_files() {
        let root = tmp("open");
        let ws = root.join("ws");
        let dir = ws.join("skills/pdf tools");
        put(&ws, "skills/pdf tools/SKILL.md", "---\nname: pdf-tools\ndescription: d\nargument-hint: [file]\n---\n\nUse the Bash tool: `python {baseDir}/scripts/x.py $1`, then `Read` ${CLAUDE_SKILL_DIR}/forms.md. Costs $3.50.\n");
        put(&ws, "skills/pdf tools/forms.md", "Forms in {baseDir}\r\n");
        put(&ws, "skills/pdf tools/scripts/x.py", "print('Chào')");
        put(&ws, "skills/pdf tools/.git/config", "hidden");
        fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n\0\0").unwrap();
        put(&root, "secret.txt", "secret");
        put(&ws, "skills/mine/SKILL.md", "---\nname: mine\ndisable-model-invocation: true\n---\nDeploy to $ARGUMENTS now.");
        let (cfg, scope) = (config(&ws), WorkspaceScope::new(&ws.to_string_lossy(), true));
        let me = format!("t-{}", uuid::Uuid::new_v4());
        let call = |args: Value| tool(&cfg, &scope, &me, &args, None);
        let here = slashed(&dir);

        let out = call(json!({ "name": "PDF_Tools", "arguments": "'my file.pdf' x" })).unwrap();
        assert!(out.contains(&format!("Its folder is `{here}`; relative paths start there. Its other files (read one with `file`): forms.md, logo.png, scripts/x.py.")), "{out}");
        assert!(out.contains("Bash is exec, Read is read_file."), "{out}");
        assert!(out.ends_with(&format!("\n\nUse the Bash tool: `python {here}/scripts/x.py my file.pdf`, then `Read` {here}/forms.md. Costs $3.50.")), "{out}");
        let again = call(json!({ "name": "pdf-tools", "arguments": "'my file.pdf' x" })).unwrap();
        assert!(again.contains("already open"), "{again}");
        assert!(call(json!({ "name": "pdf-tools", "arguments": "'my file.pdf' x" })).unwrap().contains("scripts/x.py"), "whoever asks again gets it again");

        assert_eq!(call(json!({ "name": "pdf-tools", "file": "forms.md" })).unwrap(), format!("Forms in {here}\n"));
        assert_eq!(call(json!({ "name": "pdf-tools", "file": ".\\scripts\\x.py" })).unwrap(), "print('Chào')");
        assert_eq!(call(json!({ "name": "pdf-tools", "file": dir.join("scripts").join("x.py").to_string_lossy() })).unwrap(), "print('Chào')".to_string());
        assert!(call(json!({ "name": "pdf-tools", "file": "logo.png" })).unwrap_err().contains("not a text file"));
        for out_of_it in ["../../../secret.txt", "..\\mine\\SKILL.md", "scripts/../../mine/SKILL.md", "C:/Windows/win.ini", "nope.md", "scripts", ""] {
            let r = call(json!({ "name": "pdf-tools", "file": out_of_it }));
            assert!(out_of_it.is_empty() || r.as_ref().is_err_and(|e| e.contains("Its files: forms.md")), "{out_of_it}: {r:?}");
        }

        // Only the user starts this one.
        assert!(call(json!({ "name": "mine" })).unwrap_err().contains("typing /mine"));
        let t = typed(&cfg, &scope, "/mine", "staging", None).unwrap();
        assert!(t.starts_with("The user typed /mine with: staging\n") && t.ends_with("Deploy to staging now."), "{t}");
        assert!(typed(&cfg, &scope, "/pdf", "", None).is_none(), "a typed name is taken literally");
        assert!(call(json!({})).unwrap_err().contains("missing 'name'"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_names_get_the_nearest() {
        let skills = [info("debugging", "builtin", "Find out why something fails"), info("data-analysis", "builtin", "Excel, CSV"), info("weather", "builtin", "Forecast")];
        assert_eq!(unknown(&skills, "debug"), "there is no skill 'debug'. Nearest: 'debugging'.");
        assert_eq!(unknown(&skills, "excel"), "there is no skill 'excel'. Nearest: 'data-analysis'.");
        assert_eq!(unknown(&skills, "zzz"), "there is no skill 'zzz'. There are: debugging, data-analysis, weather");
        for n in ["/debugging", "superpowers:Debugging", "skills/debugging/SKILL.md", "Data Analysis", "data_analysis"] {
            assert!(find(&skills, n).is_some(), "{n}");
        }
        assert!(find(&skills, "").is_none() && find(&skills, "///").is_none());
    }

    #[test]
    fn arguments_go_where_they_are_asked_for() {
        let f = |body: &str, args: &str| fill(body, args, &[], false);
        assert_eq!(f("Fix $ARGUMENTS now", "issue 12"), "Fix issue 12 now");
        assert_eq!(f("From $1 to $2, not $3", "'a b' c"), "From a b to c, not $3");
        assert_eq!(f("Move $0 from $1", "Bar React"), "Move Bar from React", "counted from zero when $0 is there");
        assert_eq!(f("Move $ARGUMENTS[1] and $ARGUMENTS[7]", "a b"), "Move b and $ARGUMENTS[7]");
        assert_eq!(f("Do it.", "quickly"), "Do it.\n\nArguments: quickly");
        // Prices, cells and code are no places for arguments.
        let code = "Costs $1.50, $2,000 or $3M; cell $C$1; `awk '{print $1}'`\n```sh\necho $1 $2\n```\nEnd";
        assert_eq!(f(code, "x y z"), format!("{code}\n\nArguments: x y z"));
        assert_eq!(fill("Run `gh pr view $1`", "12", &[], true), "Run `gh pr view 12`", "unless the skill declares arguments");
        assert_eq!(fill("On $branch fix $issue ($other, \\$issue, \\$1.00)", "7", &["issue".into(), "branch".into()], true), "On  fix 7 ($other, $issue, $1.00)");
        assert_eq!(f("Say $ARGUMENTS", "$1 and $ARGUMENTS"), "Say $1 and $ARGUMENTS", "what was given is not filled in again");
        assert_eq!(f("Việt ế $1 ế$", "ộ"), "Việt ế ộ ế$");
        assert_eq!(f("Fix $ARGUMENTS", ""), "Fix $ARGUMENTS");
    }

    #[test]
    fn other_clis_tool_names_are_explained() {
        assert_eq!(tool_names_note("Read the file, edit it and write a Task list. A Bash script."), None, "ordinary words");
        assert_eq!(tool_names_note("Use `Read`, the Edit tool, Bash(git log) and Grep; then mcp__gh__issue").unwrap(), "Tools it names are called differently here: Bash is exec, Read is read_file, Edit is edit_file, Grep is grep, mcp__server__tool is mcp_server_tool (tool_search finds it, call_tool runs it).");
        assert_eq!(tool_names_note("Run the **Task** tool").unwrap(), "Tools it names are called differently here: Task is spawn.");
    }
}
