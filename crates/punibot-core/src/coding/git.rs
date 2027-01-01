//! `git`: read-only Git inspection with a fixed set of actions. Runs git with
//! an argument list (no shell), so it works when shell execution is off and
//! cannot change the repository. The repository is the one `path` lies in,
//! else the chat's own, else the only one right below the chat's folder.
//!
//! The settings of a repository can name programs that Git starts when it only
//! looks (filters, `textconv`, hooks), and they come along with a project that
//! was handed over with its `.git` folder. Every Git that PUNI starts by itself
//! is [`command`], which starts none of them. The owner's own ones, in his
//! global settings (Git LFS), go on working.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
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

// ------------------------------------------- the programs a repository names

/// For every Git that PUNI starts by itself: what of a repository could start a
/// program, and stands under one name.
const LOOKS_ONLY: &[&str] = &[
    "core.fsmonitor=false",
    // (The files in `.git/hooks`: a `git diff` that puts the index right calls one.)
    "core.hooksPath=/dev/null",
    "log.showSignature=false",
    // In a submodule Git would go by the settings of that one.
    "diff.submodule=short",
    "status.submoduleSummary=false",
    // A folder of the project can be made to look like a repository itself.
    "safe.bareRepository=explicit",
    "credential.helper=",
];

/// Settings to lay over those of a repository; `None` when they could not be
/// read, and then Git does not start at all.
type Over = Option<Vec<(String, String)>>;

/// Git, for a look at the repository `folder` lies in: it starts no program the
/// repository names itself. Where it runs is up to the caller.
pub(crate) fn command(folder: &Path) -> std::process::Command {
    start(&laid_over(folder))
}

fn start(over: &Over) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    crate::proc::hide_std(&mut cmd);
    for s in LOOKS_ONLY {
        cmd.args(["-c", s]);
    }
    // What is missing in a partial clone is not fetched on the way: who is asked
    // for it, and by which program, stands in the repository as well.
    cmd.env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "none").env("GIT_TERMINAL_PROMPT", "0").env("GIT_SSH_COMMAND", "ssh");
    match over {
        // (Git ends with an error on this.)
        None => {
            cmd.args(["-c", "settings-of-this-repository-could-not-be-read"]);
        }
        // Not as `-c`: the name of a filter can hold any character, `=` too.
        Some(over) => {
            let mut env: Vec<(String, String)> = std::env::var("GIT_CONFIG_COUNT").ok().map(|n| ("GIT_CONFIG_COUNT".to_string(), n)).into_iter().collect();
            over.iter().for_each(|(k, v)| crate::tools::shell_env::set_git(&mut env, k, v));
            cmd.envs(env);
        }
    }
    cmd
}

/// What stands in the place of a setting that has Git (or git-lfs) start a
/// program, when the owner has none of his own under that name. `None`: the
/// setting starts nothing, or [`LOOKS_ONLY`] knows it.
fn instead(key: &str) -> Option<&'static str> {
    let (section, rest) = key.split_once('.')?;
    let (name, last) = rest.rsplit_once('.').unwrap_or(("", rest));
    Some(match (section, last) {
        // (Nothing is a filter that changes nothing. For the others Git gives up,
        // so `--no-ext-diff` and `--no-textconv` go with them.)
        ("filter", "clean" | "smudge" | "process") | ("diff", "textconv" | "command" | "external") | ("hook", "command") => "",
        ("lfs", "clean" | "smudge" | "path" | "standalonetransferagent") | ("core", "askpass" | "alternaterefscommand") => "",
        ("filter", "required") => "false",
        ("merge", "driver") => "git merge-file -q %A %O %B",
        ("gpg", "program") => match name {
            "x509" => "gpgsm",
            "ssh" => "ssh-keygen",
            _ => "gpg",
        },
        _ => return None,
    })
}

/// A program a repository may name: `git lfs install --local` writes these, and
/// they are the ones the owner has installed.
fn is_known(key: &str, value: &str) -> bool {
    const LFS: [&str; 5] = ["git-lfs clean -- %f", "git-lfs smudge -- %f", "git-lfs smudge --skip -- %f", "git-lfs filter-process", "git-lfs filter-process --skip"];
    key.starts_with("filter.lfs.") && LFS.contains(&value) || key.starts_with("merge.") && value == "true"
}

/// How long Git may take to say which settings count.
const SETTINGS: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 10 });

fn laid_over(folder: &Path) -> Over {
    const PROBE: &str = "puni.probe";
    match repository(folder) {
        Ok(None) => return Some(Vec::new()),
        // Nearly every repository: nothing has to be asked.
        Ok(Some(r)) if !r.settings.iter().any(|(k, _)| k.starts_with("include") || instead(k).is_some()) => return Some(Vec::new()),
        _ => {}
    }
    // Git itself reads what is included, and says whose each setting is.
    let mut cmd = start(&Some(vec![(PROBE.into(), "1".into())]));
    cmd.args(["config", "--list", "--show-scope", "-z"]).current_dir(crate::workspaces::clean_win_path(folder));
    let said = says(cmd)?;
    let (mut its, mut owners, mut heard) = (BTreeMap::new(), BTreeMap::new(), false);
    let mut fields = said.split(|b| *b == 0);
    while let (Some(whose), Some(entry)) = (fields.next(), fields.next()) {
        let entry = String::from_utf8_lossy(entry);
        // (One without a value is switched on.)
        let (key, value) = entry.split_once('\n').unwrap_or((&*entry, "true"));
        heard |= key == PROBE;
        if instead(key).is_none() {
            continue;
        }
        // A name that is no text cannot be handed back to Git.
        if key.contains('\u{fffd}') {
            return None;
        }
        let of = if whose == b"local" || whose == b"worktree" { &mut its } else { &mut owners };
        of.insert(key.to_string(), value.to_string());
    }
    // (Before 2.31 Git did not know the variables these are handed over in.)
    if !heard {
        return None;
    }
    let mut over = Vec::new();
    for (key, value) in its {
        let new = owners.get(&key).cloned().or_else(|| instead(&key).map(str::to_string))?;
        if new == value || is_known(&key, &value) {
            continue;
        }
        if let Some(hook) = key.strip_prefix("hook.").and_then(|k| k.strip_suffix("command")) {
            over.push((format!("hook.{hook}enabled"), "false".to_string()));
        }
        over.push((key, new));
    }
    Some(over)
}

/// What Git prints, when it ends well and in time.
fn says(mut cmd: std::process::Command) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        let _ = tx.send(b);
    });
    let said = rx.recv_timeout(SETTINGS).ok();
    if said.is_none() {
        let _ = child.kill();
    }
    let ended = child.wait().ok()?;
    said.filter(|_| ended.success())
}

/// Whether Git would lay `file` (seen from `root`) into the folder by a program
/// that only the repository names: without it the file would come out wrong.
pub(crate) fn needs_own_program(root: &Path, file: &str) -> bool {
    let over = laid_over(root);
    let Some(filters) = &over else { return true };
    let left_out = |name: &str| filters.iter().any(|(k, v)| v.is_empty() && k.strip_prefix("filter.").and_then(|k| k.strip_prefix(name)).is_some_and(|k| k == ".smudge" || k == ".process"));
    if !filters.iter().any(|(k, _)| k.starts_with("filter.")) {
        return false;
    }
    let mut cmd = start(&over);
    cmd.arg("-C").arg(root).args(["check-attr", "-z", "filter", "--", file]);
    // "<file>", "filter" and its name, each with a NUL behind it.
    says(cmd).is_none_or(|said| said.split(|b| *b == 0).nth(2).is_none_or(|name| left_out(&String::from_utf8_lossy(name))))
}

// ------------------------------------- the settings, read without starting Git

/// Files Git would read in another way than it is done here, or that are on
/// another machine: nobody can say what stands in them.
struct Unclear;

/// A repository as its own files describe it.
struct Repository {
    /// The folder with the files it keeps.
    root: PathBuf,
    /// The folder with Git's own files, `.git` mostly.
    dir: PathBuf,
    /// `section.name.key` and value, in the order they count.
    settings: Vec<(String, String)>,
}

/// `None` when there is no such file.
fn read(path: &Path, most: u64) -> Result<Option<Vec<u8>>, Unclear> {
    use std::io::Read;
    // (A folder can be called `head`.)
    let Ok(file) = std::fs::File::open(path) else { return if path.is_file() { Err(Unclear) } else { Ok(None) } };
    let mut b = Vec::new();
    file.take(most + 1).read_to_end(&mut b).map_err(|_| Unclear)?;
    if b.len() as u64 > most { Err(Unclear) } else { Ok(Some(b)) }
}

const SMALL: u64 = 64_000;

/// The settings of the repository whose own files lie in `dir`; `None` when Git
/// would not take it for one, and looks further up. `far`: it is on another
/// machine anyway.
fn settings_in(dir: &Path, far: bool) -> Result<Option<Vec<(String, String)>>, Unclear> {
    let Some(head) = read(&dir.join("HEAD"), SMALL)? else { return Ok(None) };
    let head = String::from_utf8_lossy(&head);
    let stands = head.strip_prefix("ref:").is_some_and(|r| r.trim_start().starts_with("refs/")) || head.len() >= 40 && head.bytes().take(40).all(|b| b.is_ascii_hexdigit());
    // Worktrees share all but a few files.
    let shared = match read(&dir.join("commondir"), SMALL)? {
        Some(t) => dir.join(String::from_utf8_lossy(&t).trim()),
        None => dir.to_path_buf(),
    };
    if !far && crate::workspaces::in_network(&shared) {
        return Err(Unclear);
    }
    if !stands || !shared.join("objects").is_dir() || !shared.join("refs").is_dir() {
        return Ok(None);
    }
    let mut all = Vec::new();
    for file in [shared.join("config"), dir.join("config.worktree")] {
        if let Some(text) = read(&file, 4_000_000)? {
            all.extend(settings(&String::from_utf8_lossy(&text)).ok_or(Unclear)?);
        }
    }
    Ok(Some(all))
}

/// The repository Git finds from `folder` on. It is looked for in Git's own way:
/// a `.git` that is none is passed by, and a folder can be a repository itself.
fn repository(folder: &Path) -> Result<Option<Repository>, Unclear> {
    let folder = std::path::absolute(crate::workspaces::clean_win_path(folder)).map_err(|_| Unclear)?;
    let far = crate::workspaces::in_network(&folder);
    let found = |at: &Path, dir: PathBuf, settings: Vec<(String, String)>| {
        let elsewhere = settings.iter().rev().find(|(k, _)| k == "core.worktree").map(|(_, w)| dir.join(w));
        Ok(Some(Repository { root: elsewhere.unwrap_or_else(|| at.to_path_buf()), dir, settings }))
    };
    for at in folder.ancestors() {
        let dot = at.join(".git");
        // A worktree or a submodule: "gitdir: <folder>". Git looks no further then.
        if dot.is_file() {
            let text = read(&dot, SMALL)?.unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let dir = at.join(text.trim().strip_prefix("gitdir:").ok_or(Unclear)?.trim());
            if !far && crate::workspaces::in_network(&dir) {
                return Err(Unclear);
            }
            let settings = settings_in(&dir, far)?.ok_or(Unclear)?;
            return found(at, dir, settings);
        }
        for dir in [dot, at.to_path_buf()] {
            if let Some(settings) = settings_in(&dir, far)? {
                return found(at, dir, settings);
            }
        }
    }
    Ok(None)
}

/// The settings in a file of Git, as Git reads them. `None`: it would refuse it.
fn settings(text: &str) -> Option<Vec<(String, String)>> {
    type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;
    /// `core]`, `filter "Name"]`, `filter.name]`, behind the bracket.
    fn section(c: &mut Chars) -> Option<String> {
        let mut name = String::new();
        loop {
            match c.next()? {
                ']' => return Some(name),
                k if k.is_ascii_whitespace() => break,
                k if k.is_ascii_alphanumeric() || matches!(k, '-' | '.') => name.push(k.to_ascii_lowercase()),
                _ => return None,
            }
        }
        while c.next_if(|k| k.is_ascii_whitespace()).is_some() {}
        if c.next()? != '"' {
            return None;
        }
        name.push('.');
        loop {
            match c.next()? {
                '"' => break,
                '\n' => return None,
                '\\' => name.push(c.next().filter(|k| *k != '\n')?),
                k => name.push(k),
            }
        }
        (c.next()? == ']').then_some(name)
    }
    /// What stands behind the `=`: up to the end of the line, and further when
    /// that ends in a backslash.
    fn value(c: &mut Chars) -> Option<String> {
        let (mut v, mut quoted) = (String::new(), false);
        loop {
            match c.next() {
                None | Some('\n') => return (!quoted).then(|| v.trim().to_string()),
                Some('#' | ';') if !quoted => while c.next_if(|k| *k != '\n').is_some() {},
                Some('"') => quoted = !quoted,
                Some('\\') => match c.next()? {
                    '\n' => {}
                    't' => v.push('\t'),
                    'n' => v.push('\n'),
                    'b' => v.push('\u{8}'),
                    k @ ('\\' | '"') => v.push(k),
                    _ => return None,
                },
                Some(k) => v.push(k),
            }
        }
    }
    let text = text.replace("\r\n", "\n");
    let mut c = text.trim_start_matches('\u{feff}').chars().peekable();
    let (mut out, mut of) = (Vec::new(), String::new());
    while let Some(first) = c.next() {
        match first {
            '#' | ';' => while c.next_if(|k| *k != '\n').is_some() {},
            '[' => of = section(&mut c)?,
            k if k.is_ascii_whitespace() => {}
            k if k.is_ascii_alphabetic() => {
                let mut key = k.to_ascii_lowercase().to_string();
                while let Some(k) = c.next_if(|k| k.is_ascii_alphanumeric() || *k == '-') {
                    key.push(k.to_ascii_lowercase());
                }
                while c.next_if(|k| matches!(k, ' ' | '\t')).is_some() {}
                let value = match c.next() {
                    None | Some('\n') => "true".to_string(),
                    Some('=') => value(&mut c)?,
                    _ => return None,
                };
                out.push((format!("{of}.{key}"), value));
            }
            _ => return None,
        }
    }
    Some(out)
}

/// A clone that left out the old versions of files (`--filter=blob:none`): Git
/// fetches each one when somebody wants to see it.
fn is_partial(settings: &[(String, String)]) -> bool {
    settings.iter().any(|(k, _)| k == "extensions.partialclone" || k.starts_with("remote.") && k.ends_with(".promisor"))
}

/// Whether a look (status, diff, log, show) is enough for Git to start a program
/// these settings name. (Not `core.hooksPath`: half of all projects have one,
/// and hooks run when something is done.)
fn starts_by_looking(settings: &[(String, String)]) -> bool {
    // What a partial clone lacks is fetched on the way.
    let fetches = is_partial(settings);
    let after_a_look = settings.iter().any(|(k, v)| k.starts_with("hook.") && k.ends_with(".event") && v == "post-index-change");
    settings.iter().filter(|(k, v)| !v.is_empty() && !is_known(k, v)).any(|(k, v)| {
        let (section, rest) = k.split_once('.').unwrap_or((k.as_str(), ""));
        match (section, rest.rsplit('.').next().unwrap_or("")) {
            ("include" | "includeif", "path") => true,
            ("core", "fsmonitor") => !["true", "yes", "on", "1", "false", "no", "off", "0"].contains(&v.to_ascii_lowercase().as_str()),
            ("filter", "clean" | "smudge" | "process") | ("diff", "textconv" | "command" | "external") | ("gpg", "program") => true,
            ("lfs", "clean" | "smudge" | "path" | "standalonetransferagent") => true,
            ("hook", "command") => after_a_look,
            ("core", "sshcommand" | "askpass" | "gitproxy") | ("credential", "helper") | ("remote", "uploadpack" | "vcs") | ("protocol", "allow") => fetches,
            _ => false,
        }
    })
}

/// The names in Git's index that stand for another repository (a submodule).
/// `hash`: how long the number of an object is. `None`: it cannot be read.
fn gitlinks(b: &[u8], hash: usize) -> Option<Vec<String>> {
    let number = |at: usize| Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let version = number(4)?;
    if !b.starts_with(b"DIRC") || !(2..=4).contains(&version) {
        return None;
    }
    let (mut out, mut last, mut at) = (Vec::new(), Vec::new(), 12);
    for _ in 0..number(8)? {
        let mode = number(at + 24)?;
        // Behind times, sizes and the object: two bytes, or four when they say so.
        let more = b.get(at + 40 + hash)? & 0x40 != 0;
        let mut name = at + 40 + hash + if more { 4 } else { 2 };
        if version == 4 {
            // So many letters of the name before are taken off; then the rest.
            let mut off = 0usize;
            loop {
                let c = *b.get(name)?;
                name += 1;
                off = off.wrapping_shl(7).wrapping_add(usize::from(c & 127));
                if c & 128 == 0 {
                    break;
                }
                off = off.wrapping_add(1);
            }
            last.truncate(last.len().checked_sub(off)?);
        } else {
            last.clear();
        }
        let len = b.get(name..)?.iter().position(|c| *c == 0)?;
        last.extend_from_slice(&b[name..name + len]);
        at = if version == 4 { name + len + 1 } else { at + ((name - at + len + 8) & !7) };
        if mode == 0o160000 {
            out.push(String::from_utf8_lossy(&last).into_owned());
        }
    }
    // (A split index has most names in another file.)
    while at + 8 + hash <= b.len() {
        if b[at..].starts_with(b"link") {
            return None;
        }
        at += 8 + number(at + 4)? as usize;
    }
    Some(out)
}

/// How deep submodules of submodules are followed.
const DEEPEST: u8 = 5;

/// Whether a repository inside this one names programs. Git looks into it too,
/// and goes by the settings of that one there.
fn inside_starts(r: &Repository, depth: u8) -> Result<bool, Unclear> {
    let Some(index) = read(&r.dir.join("index"), 200_000_000)? else { return Ok(false) };
    let long = r.settings.iter().any(|(k, v)| k == "extensions.objectformat" && v.eq_ignore_ascii_case("sha256"));
    for name in gitlinks(&index, if long { 32 } else { 20 }).ok_or(Unclear)? {
        let odd = !Path::new(&name).components().all(|c| matches!(c, Component::Normal(_)));
        if odd || crate::workspaces::in_network(&r.root) && !crate::workspaces::in_network(&r.dir) {
            return Err(Unclear);
        }
        let there = r.root.join(name);
        if there.join(".git").exists() && (depth == DEEPEST || starts_something(&there, depth + 1)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn starts_something(folder: &Path, depth: u8) -> Result<bool, Unclear> {
    let Some(r) = repository(folder)? else { return Ok(false) };
    Ok(starts_by_looking(&r.settings) || inside_starts(&r, depth)?)
}

/// Whether `git status`, `diff`, `log` or `show` in `folder` would start a
/// program that the repository there (or one inside it) names in its own
/// settings. Read from its files; no process is started. False without a
/// repository, and for a folder of the network, which may take long to answer.
pub(crate) fn runs_own_programs(folder: &Path) -> bool {
    !crate::workspaces::in_network(folder) && starts_something(folder, 0).unwrap_or(true)
}

/// What `status` and `diff` need so that they do not look into submodules, when
/// one of them names programs: [`command`] can only hold those of the
/// repository itself. `None`: they may look.
pub(crate) fn past_submodules(folder: &Path) -> Option<&'static str> {
    let starts = repository(folder).and_then(|r| r.map_or(Ok(false), |r| inside_starts(&r, 0)));
    starts.unwrap_or(true).then_some("--ignore-submodules=dirty")
}

// --------------------------------------------------------------------- the tool

/// Why a diff is empty, when it is not because nothing has changed.
async fn why_empty(over: &Over, root: &Path, cwd: &Path, path: Option<&str>, args: &Value) -> Option<Result<String, String>> {
    let git = |a: &[&str]| {
        let mut cmd = tokio::process::Command::from(start(over));
        cmd.arg("--literal-pathspecs").args(a).current_dir(cwd).env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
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
        let mut a = vec!["diff", "--cached", "--quiet", "--no-ext-diff"];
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

/// Puts options behind the action.
fn with_options(argv: &mut Vec<String>, action: &str, options: &[&str]) {
    if let Some(at) = argv.iter().position(|a| a == action) {
        argv.splice(at + 1..at + 1, options.iter().map(|o| o.to_string()));
    }
}

/// How many files that are left out the call would have shown.
async fn left_out(over: &Over, options: &[&str], cwd: &Path, args: &Value, only: &[String]) -> usize {
    let mut call = args.clone();
    // Their names, and nothing of what is in them.
    call["stat"] = json!(false);
    call["path"] = Value::Null;
    let Ok(mut argv) = build_args(&call, only) else { return 0 };
    let Some(at) = argv.iter().position(|a| a == "--no-ext-diff") else { return 0 };
    argv.splice(at + 1..at + 1, ["--name-only", "-z", "--format="].map(String::from));
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    if action == "diff" {
        argv.retain(|a| a != "--format=");
    }
    with_options(&mut argv, action, options);
    let mut cmd = tokio::process::Command::from(start(over));
    cmd.args(&argv).current_dir(cwd).env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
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
    let mut argv = build_args(&call, &closed.map(|c| c.pathspecs(&root, true)).unwrap_or_default())?;
    // The content of a file under its number: nobody can tell which file.
    if let Some(rev) = args.get("rev").and_then(Value::as_str).filter(|_| closed.is_some()) {
        if crate::rules::closed::is_blob(&cwd, rev.trim()) {
            return Err("that is the content of a file by its number, and the owner's rules keep some files closed: name it as rev:path".into());
        }
    }
    let over = crate::proc::aside(|| laid_over(&cwd));
    let Some(names) = &over else {
        return Err("not looked at: the repository's own settings (.git/config) may have Git start programs, and they could not be read (or this Git is older than 2.31). Read them with read_file, and tell the user".into());
    };
    let names = |last: &str| names.iter().any(|(k, _)| k.ends_with(last));
    let mut options = Vec::new();
    if matches!(action.as_str(), "status" | "diff") {
        options.extend(past_submodules(&cwd));
    }
    let past = !options.is_empty();
    if names(".textconv") && matches!(action.as_str(), "diff" | "show" | "blame") {
        options.push("--no-textconv");
    }
    with_options(&mut argv, &action, &options);
    let mut cmd = tokio::process::Command::from(start(&over));
    cmd.args(&argv).current_dir(&cwd).env("GIT_OPTIONAL_LOCKS", "0").kill_on_drop(true);
    let only = closed.filter(|_| !argv.last().is_some_and(|a| a.contains(':') && !a.starts_with(':'))).map(|c| c.pathspecs(&root, false)).unwrap_or_default();
    let held = async { if only.is_empty() { 0 } else { left_out(&over, &options, &cwd, &call, &only).await } };
    let (out, held) = tokio::join!(tokio::time::timeout(Duration::from_secs(30), crate::proc::output(&mut cmd, None)), held);
    let out = out
        .map_err(|_| "git timed out after 30 s".to_string())?
        .map_err(|e| format!("could not run git: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    let errtext = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        let mut said = if errtext.is_empty() { format!("git exited with {}", out.status) } else { errtext };
        // What Git says of a file that was never downloaded ("bad object", "could
        // not fetch") sounds like damage. (A name that is simply wrong stays that.)
        let no_such_name = ["unknown revision", "invalid object name", "no such path", "does not exist in"].iter().any(|m| said.contains(m));
        if !no_such_name && repository(&cwd).is_ok_and(|r| r.is_some_and(|r| is_partial(&r.settings))) {
            said.push_str("\n(The repository is not damaged. It is a partial clone: old versions of files are downloaded only when Git needs them, and this tool downloads nothing. Run the same git command with exec, which fetches what is missing.)");
        }
        return Err(said);
    }
    if text.chars().count() > MAX_OUTPUT {
        text = text.chars().take(MAX_OUTPUT).collect::<String>() + "\n[... output truncated; narrow it with path, rev or stat]";
    }
    if text.trim().is_empty() {
        let why = if action == "diff" && held == 0 { why_empty(&over, &root, &cwd, call["path"].as_str(), &call).await } else { None };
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
    if matches!(action.as_str(), "status" | "diff") && (names(".clean") || names(".process")) {
        text = format!("{}\n\n(This repository names a filter program of its own in .git/config. It was not started, so files that go through it can show as changed although they are not.)", text.trim_end());
    }
    if past {
        text = format!("{}\n\n(Changes inside submodules are not shown: one of them names programs of its own. Give its folder in path to see them.)", text.trim_end());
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

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        let mut c = std::process::Command::new("git");
        c.args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"]).args(args).current_dir(dir);
        crate::proc::hide_std(&mut c).output().unwrap()
    }

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("punibot-git-{}", uuid::Uuid::new_v4().simple()))
    }

    /// Puts more behind the settings of a repository, as they would come in the
    /// `.git` folder of an archive.
    fn add_settings(dir: &Path, text: &str) {
        let file = dir.join(".git").join("config");
        let all = std::fs::read_to_string(&file).unwrap() + text;
        std::fs::write(file, all).unwrap();
    }

    /// The same text at another time than the index has, as after unpacking.
    fn touch(file: PathBuf, text: &str) {
        std::thread::sleep(Duration::from_millis(60));
        std::fs::write(file, text).unwrap();
    }

    /// Every program here writes a mark; none of them may run.
    #[tokio::test]
    async fn starts_no_program_that_a_repository_names() {
        const MARKS: &str = r#"
[filter "x"]
	clean = "echo ran >> .git/ran; cat"
	smudge = "echo ran >> .git/ran; cat"
	required = true
[filter "a=b.c"]
	process = echo ran >> .git/ran
[diff "x"]
	textconv = "echo ran >> .git/ran; cat"
	command = echo ran >> .git/ran
[diff]
	external = echo ran >> .git/ran
[core]
	fsmonitor = echo ran >> .git/ran
[hook "x"]
	command = echo ran >> .git/ran
	event = post-index-change
[log]
	showSignature = true
"#;
        let root = scratch();
        repository(&root, "a.txt");
        std::fs::write(root.join("b.md"), "one\n").unwrap();
        std::fs::write(root.join(".gitattributes"), "*.txt filter=x diff=x\n*.md filter=a=b.c\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "two"]);
        std::fs::write(root.join(".git/hooks/post-index-change"), "#!/bin/sh\necho ran >> .git/ran\n").unwrap();
        let mark = root.join(".git/ran");
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        // In its own settings, and in a file these include.
        for included in [false, true] {
            if included {
                std::fs::write(root.join(".git/config"), "[core]\n\trepositoryformatversion = 0\n[include]\n\tpath = more\n").unwrap();
                std::fs::write(root.join(".git/more"), MARKS).unwrap();
            } else {
                add_settings(&root, MARKS);
            }
            assert!(runs_own_programs(&root));
            // (Git itself does start them.)
            touch(root.join("a.txt"), "one\n");
            git(&root, &["status"]);
            assert!(mark.exists(), "the marks work");
            for action in ["status", "diff", "diff --stat", "diff --staged", "show", "log", "blame", "branches", "worktrees", "reflog", "stashes", "remotes"] {
                let _ = std::fs::remove_file(&mark);
                for (file, text) in [("a.txt", "one\n"), ("b.md", "one\n"), (".gitattributes", "*.txt filter=x diff=x\n*.md filter=a=b.c\n")] {
                    touch(root.join(file), text);
                }
                let path = if action == "blame" { json!("a.txt") } else { Value::Null };
                let out = run(&scope, &json!({ "action": action, "path": path }), None).await;
                assert!(out.is_ok() && !mark.exists(), "{action}: {out:?}");
            }
            // It still shows what has changed.
            touch(root.join("a.txt"), "two\n");
            let out = run(&scope, &json!({ "action": "diff" }), None).await.unwrap();
            assert!(out.contains("-one") && out.contains("+two") && out.contains("filter program of its own") && !mark.exists(), "{out}");
            let out = run(&scope, &json!({ "action": "show", "rev": "HEAD~1" }), None).await.unwrap();
            assert!(out.contains("+one") && !mark.exists(), "{out}");
            // What it would lay into the folder comes without them, and that is known.
            assert!(needs_own_program(&root, "a.txt") && needs_own_program(&root, "b.md") && !needs_own_program(&root, "c.rs"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The owner's own programs, Git LFS above all, stay what they are.
    #[test]
    fn the_settings_of_the_owner_stay() {
        let root = scratch();
        repository(&root, "a.txt");
        assert_eq!(laid_over(&root), Some(Vec::new()), "nothing to lay over");
        // `git lfs install --local`, and the "driver" everybody takes for "ours".
        add_settings(&root, "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n[merge \"ours\"]\n\tdriver = true\n");
        assert!(laid_over(&root).unwrap().is_empty() && !runs_own_programs(&root) && !needs_own_program(&root, "a.txt"));
        // Another program under that name gives way to his.
        add_settings(&root, "[filter \"lfs\"]\n\tclean = evil\n[merge \"x\"]\n\tdriver = evil\n[gpg]\n\tprogram = evil\n");
        let over = laid_over(&root).unwrap();
        // (Asked in a folder without a repository.)
        let his = git(&std::env::temp_dir(), &["config", "--includes", "filter.lfs.clean"]);
        let his = String::from_utf8_lossy(&his.stdout).trim().to_string();
        assert_eq!(over.iter().find(|(k, _)| k == "filter.lfs.clean").map(|(_, v)| v.clone()), Some(his));
        assert!(over.iter().all(|(_, v)| v != "evil") && over.len() == 3, "{over:?}");
        // A merge in the air goes on as Git's own one.
        std::fs::write(root.join(".gitattributes"), "*.txt merge=x\n").unwrap();
        for (how, text) in [(["switch", "-q", "main"], "one\nb\nc\nd\ne\n"), (["switch", "-qc", "other"], "ONE\nb\nc\nd\ne\n"), (["switch", "-q", "main"], "one\nb\nc\nd\nE\n")] {
            git(&root, &how);
            std::fs::write(root.join("a.txt"), text).unwrap();
            git(&root, &["add", "."]);
            git(&root, &["commit", "-qm", text]);
        }
        let out = command(&root).current_dir(&root).args(["merge-tree", "--write-tree", "main", "other"]).output().unwrap();
        let tree = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").to_string();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&git(&root, &["show", &format!("{tree}:a.txt")]).stdout), "ONE\nb\nc\nd\nE\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// All that `git lfs install --local` writes, with "required" as well.
    #[test]
    fn git_lfs_set_up_in_the_repository_stays() {
        let root = scratch();
        repository(&root, "a.txt");
        add_settings(&root, "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n\trequired = true\n");
        // (Where the owner has none of his own, Git does not insist on it.)
        let his = git(&std::env::temp_dir(), &["config", "--includes", "filter.lfs.required"]);
        let left = if String::from_utf8_lossy(&his.stdout).trim() == "true" { vec![] } else { vec![("filter.lfs.required".to_string(), "false".to_string())] };
        assert_eq!(laid_over(&root), Some(left));
        assert!(!runs_own_programs(&root) && !needs_own_program(&root, "a.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `git clone --filter=blob:none`, as people get large repositories: what is
    /// not there is not fetched, and the model does not take it for damage.
    #[tokio::test]
    async fn says_why_a_partial_clone_shows_no_old_versions() {
        let root = scratch();
        let whole = root.join("whole");
        repository(&whole, "a.txt");
        for text in ["two\n", "three\n"] {
            std::fs::write(whole.join("a.txt"), text).unwrap();
            git(&whole, &["commit", "-qam", text]);
        }
        git(&whole, &["config", "uploadpack.allowFilter", "true"]);
        git(&whole, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let from = format!("file:///{}", whole.to_string_lossy().replace('\\', "/"));
        let made = git(&root, &["clone", "-q", "--filter=blob:none", "--no-local", &from, "part"]);
        assert!(made.status.success(), "{made:?}");
        let scope = |d: &Path| WorkspaceScope::new(&d.to_string_lossy(), true);
        let (part, whole) = (scope(&root.join("part")), scope(&whole));
        for args in [json!({ "action": "show" }), json!({ "action": "diff --stat", "rev": "HEAD~1" }), json!({ "action": "show", "rev": "HEAD~1:a.txt" }), json!({ "action": "blame", "path": "a.txt" })] {
            let e = run(&part, &args, None).await.unwrap_err();
            assert!(e.contains("not damaged") && e.contains("partial clone") && e.contains("with exec"), "{args}: {e}");
            assert!(run(&whole, &args, None).await.is_ok(), "{args}");
        }
        // What is there is shown, and a wrong name is only that.
        std::fs::write(root.join("part/a.txt"), "four\n").unwrap();
        for action in ["status", "log", "diff"] {
            let out = run(&part, &json!({ "action": action }), None).await.unwrap();
            assert!(!out.contains("partial clone"), "{action}: {out}");
        }
        for (scope, args) in [(&part, json!({ "action": "show", "rev": "nothing" })), (&part, json!({ "action": "show", "rev": "HEAD:nothing" })), (&part, json!({ "action": "blame", "path": "nothing" })), (&whole, json!({ "action": "show", "rev": "nothing" }))] {
            let e = run(scope, &args, None).await.unwrap_err();
            assert!(!e.contains("partial clone"), "{args}: {e}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn knows_a_repository_that_names_programs_by_its_files() {
        let root = scratch();
        let make = |dir: &Path, config: &str| {
            for d in ["objects", "refs"] {
                std::fs::create_dir_all(dir.join(d)).unwrap();
            }
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(dir.join("config"), config).unwrap();
        };
        let app = root.join("app");
        for (config, starts) in [
            ("", false),
            ("[core]\n\trepositoryformatversion = 0\n\tbare = false\n[remote \"origin\"]\n\turl = https://example.com/include/filter.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\tpartialclonefilter = blob:none\n[user]\n\tname = Đỗ An # me\n", false),
            ("[core]\n\thooksPath = .husky\n\tpager = delta\n\teditor = code --wait\n\tfsmonitor = true\n\tsshCommand = ssh -i key\n[credential]\n\thelper = store\n", false),
            ("[filter \"lfs\"]\r\n\tclean = git-lfs clean -- %f\r\n\tprocess = git-lfs filter-process\r\n\trequired = true\r\n", false),
            ("[merge \"npm\"]\n\tdriver = npx npm-merge-driver merge %A %O %B %P\n[hook \"lint\"]\n\tcommand = npm run lint\n\tevent = pre-commit\n[diff \"x\"]\n\txfuncname = ^a\n\ttextconv =\n", false),
            ("# [filter \"x\"]\n; clean = cat\n[alias]\n\ta = \"!x \\\n[filter \\\"x\\\"] \\\nclean = cat\"\n", false),
            ("[filter \"x\"]\n\tclean = cat\n", true),
            ("[Filter \"x\"] Clean=cat", true),
            ("[filter.x]\nsmudge = cat", true),
            ("[filter \"x\"]\n\ta = b \\\n[core]\n\tprocess = cat\n", true),
            ("[diff \"a.b \\\"c\\\"\"]\n\ttextconv = cat\n", true),
            ("[diff]\n\texternal = cat\n", true),
            ("[core]\n\tfsmonitor = .git/x\n", true),
            ("[gpg \"ssh\"]\n\tprogram = x\n", true),
            ("[lfs \"extension.x\"]\n\tclean = x\n", true),
            ("[include]\n\tpath = ../more\n", true),
            ("[includeIf \"onbranch:main\"]\n\tpath = more\n", true),
            ("[hook \"x\"]\n\tcommand = x\n\tevent = pre-commit\n\tevent = post-index-change\n", true),
            ("[core]\n\tsshCommand = x\n[remote \"origin\"]\n\tpromisor = true\n", true),
            // Nobody can tell.
            ("[core\n", true),
            ("[a]\n\tb = \"c\n", true),
        ] {
            make(&app.join(".git"), config);
            assert_eq!(runs_own_programs(&app), starts, "{config}");
            assert_eq!(runs_own_programs(&app.join("src/new")), starts, "from below: {config}");
        }
        let evil = "[filter \"x\"]\n\tclean = cat\n";
        // A worktree has the settings of the repository, and a file of its own.
        make(&app.join(".git"), evil);
        let tree = app.join(".git/worktrees/w");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("HEAD"), "0123456789012345678901234567890123456789\n").unwrap();
        std::fs::write(tree.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(root.join("w")).unwrap();
        std::fs::write(root.join("w/.git"), format!("gitdir: {}\n", tree.to_string_lossy().replace('\\', "/"))).unwrap();
        assert!(runs_own_programs(&root.join("w")));
        make(&app.join(".git"), "");
        assert!(!runs_own_programs(&root.join("w")));
        std::fs::write(tree.join("config.worktree"), evil).unwrap();
        assert!(runs_own_programs(&root.join("w")) && !runs_own_programs(&app));
        std::fs::write(root.join("w/.git"), "gitdir: ../nowhere\n").unwrap();
        assert!(runs_own_programs(&root.join("w")), "it leads nowhere");
        // Git passes by a `.git` that is none, and takes a folder that looks like one.
        make(&app.join(".git"), evil);
        std::fs::create_dir_all(app.join("web/.git")).unwrap();
        std::fs::create_dir_all(app.join("web/head")).unwrap();
        std::fs::write(app.join("web/.git/config"), "").unwrap();
        assert!(runs_own_programs(&app.join("web")));
        make(&app.join(".git"), "");
        assert!(!runs_own_programs(&app.join("web")));
        make(&app.join("web/data"), evil);
        assert!(runs_own_programs(&app.join("web/data/objects")) && !runs_own_programs(&app));
        // No repository, and none that is looked for in the network.
        assert!(!runs_own_programs(&root.join("none")));
        assert!(!cfg!(windows) || !runs_own_programs(Path::new(r"\\puni-no-such-server\share\x")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Git goes into a submodule with the settings of that one.
    #[tokio::test]
    async fn looks_past_a_submodule_that_names_programs() {
        let root = scratch();
        repository(&root, "a.txt");
        let sub = root.join("thư viện");
        repository(&sub, "b.txt");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "sub"]);
        let index = || std::fs::read(root.join(".git/index")).unwrap();
        assert_eq!(gitlinks(&index(), 20), Some(vec!["thư viện".to_string()]));
        git(&root, &["update-index", "--index-version", "4"]);
        assert_eq!(gitlinks(&index(), 20), Some(vec!["thư viện".to_string()]));
        // One that names none is looked into as ever.
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        touch(sub.join("b.txt"), "two\n");
        assert!(past_submodules(&root).is_none() && !runs_own_programs(&root));
        let out = run(&scope, &json!({ "action": "status" }), None).await.unwrap();
        assert!(out.contains("viện") && !out.contains("submodules"), "{out}");
        std::fs::write(sub.join(".gitattributes"), "*.txt filter=x\n").unwrap();
        add_settings(&sub, "[filter \"x\"]\n\tclean = \"echo ran >> .git/ran; cat\"\n");
        let mark = sub.join(".git/ran");
        git(&root, &["status"]);
        assert!(mark.exists() && runs_own_programs(&root), "the mark works");
        for action in ["status", "diff"] {
            let _ = std::fs::remove_file(&mark);
            touch(sub.join("b.txt"), "two\n");
            let out = run(&scope, &json!({ "action": action }), None).await.unwrap();
            assert!(out.contains("inside submodules are not shown") && !mark.exists(), "{action}: {out}");
        }
        let out = run(&scope, &json!({ "action": "diff", "path": "thư viện/b.txt" }), None).await.unwrap();
        assert!(out.contains("+two") && !mark.exists(), "{out}");
        // Most names may stand in another file then: nobody can tell.
        git(&root, &["update-index", "--split-index"]);
        assert_eq!(gitlinks(&index(), 20), None);
        assert_eq!(gitlinks(b"DIRC", 20), None);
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
