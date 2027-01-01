//! Checks that have to have passed: before a commit (`Trước khi commit`) and
//! before work is done (`Trước khi xong`).
//!
//! A check that passed is kept with a print of the working tree as it stood
//! when it ended ([`Tree`]) and counts as long as the files stand that way.
//! Staging changes nothing; an edit does, whoever made it: a file tool, a shell
//! command, a helper, a coding CLI or the owner. What has passed belongs to
//! the chat ([`Proofs`]), so "run the tests" and "now commit" may be two
//! messages, and a check may end in the background.
//!
//! Prints cost two or three processes and are taken only when a rule of these
//! kinds exists: before the first step of a turn that acts, before a check runs
//! and when it has ended (what was saved meanwhile it may not have seen), before
//! a commit and at the end of the work.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use super::line::{self, Waiting};
use super::{actions, scripts, Check, Guard, Kind, Rule, Violation};
use crate::coding::command_files::{effects, Only};
use crate::coding::project::{git_root, is_outer};
use crate::coding::project_commands;
use crate::state::WorkspaceScope;
use crate::turn_tools::Done;
use crate::workspaces::path_is_within;

// ------------------------------------------------------- the working tree

/// Files a print holds at most; of a folder that is no repository it holds all.
const MOST_CHANGED: usize = 5_000;
const MOST_FILES: usize = 20_000;
/// Files are compared by what is in them up to this size, all together up to
/// [`READ_ROOM`]; larger ones by size and time.
const READ_FILE: u64 = 1_000_000;
const READ_ROOM: u64 = 16_000_000;

/// Windows stamps files with a clock that moves every 16 ms: one written just
/// now may say that it is a little older.
pub(crate) const COARSE: Duration = Duration::from_millis(20);

/// How a file stands.
#[derive(Debug, Clone)]
struct Mark {
    len: u64,
    /// When it was last written (nanoseconds).
    time: u64,
    hash: Option<u64>,
    /// Git does not know it yet.
    new: bool,
}

impl Mark {
    /// (A file written again with the same words, or put back, is the same.)
    fn same(&self, other: &Mark) -> bool {
        self.len == other.len
            && match (self.hash, other.hash) {
                (Some(a), Some(b)) => a == b,
                _ => self.time == other.time,
            }
    }
}

fn nanos(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// `room`: how much may still be read.
fn mark(path: &Path, new: bool, room: &mut u64) -> Option<Mark> {
    let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let hash = (m.len() <= READ_FILE && m.len() <= *room).then(|| std::fs::read(path).ok()).flatten().map(|b| {
        *room -= m.len();
        crate::tools::file_state::hash(&b)
    });
    Some(Mark { len: m.len(), time: m.modified().map_or(0, nanos), hash, new })
}

/// The files of a folder at one moment. In a repository only those that differ
/// from its last commit, which Git finds in no time.
#[derive(Debug, Clone)]
pub struct Tree {
    pub root: PathBuf,
    git: bool,
    /// The last commit.
    head: String,
    /// `None`: the file is gone.
    files: BTreeMap<String, Option<Mark>>,
    /// False when there were more files than are looked at.
    whole: bool,
    at: SystemTime,
}

/// What tools leave behind; no work on the project.
fn leftover(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with(".coverage") || matches!(n.as_str(), ".eslintcache" | "nohup.out" | "thumbs.db" | ".ds_store" | "desktop.ini" | ".stylelintcache") || [".log", ".pyc", ".tmp", ".swp", ".tsbuildinfo", ".pid", "~"].iter().any(|e| n.ends_with(e))
}

/// What PUNI keeps in its own workspace: written behind the scenes, too.
fn puni_keeps(name: &str) -> bool {
    matches!(name.split('/').next().unwrap_or(""), "memory" | "cron" | "triggers" | "plans" | "prompts" | "skills" | "plugins" | "SOUL.md" | "USER.md" | "AGENTS.md" | "HEARTBEAT.md" | "MEMORY.md")
}

fn same_folder(a: &Path, b: &Path) -> bool {
    path_is_within(a, b) && path_is_within(b, a)
}

/// Runs a Git command that only looks. `None` when it failed.
async fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = tokio::process::Command::from(crate::proc::aside(|| crate::coding::git::command(root)));
    cmd.args(["--no-optional-locks", "-c", "core.quotepath=false"])
        .args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output()).await.ok()?.ok()?;
    out.status.success().then_some(out.stdout)
}

/// The last commit and the changed files in `git status --porcelain=v2
/// --branch -z`, each with whether Git does not know it.
fn listed(out: &[u8]) -> (String, Vec<(String, bool)>) {
    let text = String::from_utf8_lossy(out);
    let (mut head, mut files) = (String::new(), Vec::new());
    for e in text.split('\0') {
        let (kind, rest) = e.split_once(' ').unwrap_or((e, ""));
        // The path stands behind so many other fields.
        let behind = |n: usize| rest.splitn(n + 1, ' ').nth(n).map(str::to_string);
        match kind {
            "#" => {
                if let Some(oid) = rest.strip_prefix("branch.oid ") {
                    head = oid.to_string();
                }
            }
            "1" => files.extend(behind(7).map(|p| (p, false))),
            "2" => files.extend(behind(8).map(|p| (p, false))),
            "u" => files.extend(behind(9).map(|p| (p, false))),
            "?" => files.push((rest.to_string(), true)),
            _ => {}
        }
    }
    (head, files)
}

impl Tree {
    /// The files around `folder` as they stand now: its repository, else the
    /// folder. `None` for the home folder and drives, which are no project.
    /// `workspace`: PUNI's own, whose notes about itself do not count.
    pub async fn of(folder: &Path, workspace: &Path) -> Option<Tree> {
        let at = SystemTime::now();
        if let Some(root) = git_root(folder) {
            let own = same_folder(&root, workspace);
            let submodules = crate::coding::git::past_submodules(&root).unwrap_or("--ignore-submodules=none");
            if let Some(out) = git(&root, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal", "--no-renames", submodules]).await {
                return tokio::task::spawn_blocking(move || Self::in_git(root, &out, own, at)).await.ok();
            }
        }
        Self::of_folder(folder, workspace, at).await
    }

    async fn of_folder(folder: &Path, workspace: &Path, at: SystemTime) -> Option<Tree> {
        if is_outer(folder) || !folder.is_dir() {
            return None;
        }
        let (root, own) = (folder.to_path_buf(), same_folder(folder, workspace));
        tokio::task::spawn_blocking(move || Self::in_folder(root, own, at)).await.ok()
    }

    /// The same folder now, looked at in the same way (a repository may have
    /// been made in it meanwhile).
    async fn again(&self, workspace: &Path) -> Option<Tree> {
        if self.git { Self::of(&self.root, workspace).await } else { Self::of_folder(&self.root, workspace, SystemTime::now()).await }
    }

    fn in_git(root: PathBuf, out: &[u8], own: bool, at: SystemTime) -> Tree {
        let (head, list) = listed(out);
        let mut t = Tree { root, git: true, head, files: BTreeMap::new(), whole: true, at };
        let mut room = READ_ROOM;
        for (name, new) in list {
            let last = name.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if own && puni_keeps(&name) || new && (leftover(last) || name.ends_with('/') && crate::tools::made_by_tools(last)) {
                continue;
            }
            let full = t.root.join(&name);
            // A new folder, or a submodule: what is in it.
            let inside: Vec<PathBuf> = if full.is_dir() { crate::tools::files_below(&full).take(MOST_CHANGED).collect() } else { vec![full] };
            for f in inside {
                if t.files.len() >= MOST_CHANGED {
                    t.whole = false;
                    return t;
                }
                let rel = f.strip_prefix(&t.root).map_or_else(|_| name.clone(), |r| r.to_string_lossy().replace('\\', "/"));
                if !new || !leftover(rel.rsplit('/').next().unwrap_or("")) {
                    t.files.insert(rel, mark(&f, new, &mut room));
                }
            }
        }
        t
    }

    fn in_folder(root: PathBuf, own: bool, at: SystemTime) -> Tree {
        let mut t = Tree { root, git: false, head: String::new(), files: BTreeMap::new(), whole: true, at };
        let started = Instant::now();
        let looked = |e: &walkdir::DirEntry| e.depth() == 0 || !(e.file_type().is_dir() && e.file_name().to_str().is_some_and(crate::tools::made_by_tools));
        let mut n = 0;
        for e in walkdir::WalkDir::new(&t.root).sort_by_file_name().into_iter().filter_entry(looked).flatten() {
            n += 1;
            if n > MOST_FILES || started.elapsed() > Duration::from_secs(3) {
                t.whole = false;
                break;
            }
            let Ok(rel) = e.path().strip_prefix(&t.root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !e.file_type().is_file() || leftover(rel.rsplit('/').next().unwrap_or("")) || own && puni_keeps(&rel) {
                continue;
            }
            // (Windows gives size and time with the name.)
            if let Ok(m) = e.metadata() {
                t.files.insert(rel, Some(Mark { len: m.len(), time: m.modified().map_or(0, nanos), hash: None, new: true }));
            }
        }
        t
    }

    /// Files that do not stand as they did at `old`, commits aside.
    fn differs(&self, old: &Tree) -> Vec<String> {
        let mut room = READ_ROOM;
        let same = |a: &Option<Mark>, b: &Option<Mark>| match (a, b) {
            (Some(a), Some(b)) => a.same(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let mut out: Vec<String> = Vec::new();
        for (name, was) in &old.files {
            let now = match self.files.get(name) {
                Some(m) => m.clone(),
                // In the last commit by now, or as it was in it.
                None if self.git => mark(&self.root.join(name), false, &mut room),
                None => None,
            };
            if !same(was, &now) {
                out.push(name.clone());
            }
        }
        out.extend(self.files.keys().filter(|n| !old.files.contains_key(*n)).cloned());
        out
    }

    /// Whether every file stands as it did at `old`. `quiet`: nothing that
    /// acts has run since, which decides for a folder too large to be seen
    /// whole.
    async fn same_as(&self, old: &Tree, quiet: bool) -> bool {
        if self.git != old.git || !same_folder(&self.root, &old.root) || !(self.whole && old.whole || quiet) || !self.differs(old).is_empty() {
            return false;
        }
        if self.head == old.head {
            return true;
        }
        // Committed since: fine when it was seen before. Another branch, or
        // somebody else's commits, are other files.
        self.committed_since(old).await.is_some_and(|files| files.iter().all(|(n, _)| old.files.contains_key(n)))
    }

    /// The files in which the last commit differs from that at `old`, each with
    /// whether it is a new one. `None` when Git cannot tell.
    async fn committed_since(&self, old: &Tree) -> Option<Vec<(String, bool)>> {
        let first = old.head.starts_with('(');
        let out = if first { git(&self.root, &["ls-tree", "-r", "--name-only", "-z", &self.head]).await } else { git(&self.root, &["diff", "--name-status", "--no-renames", "-z", &old.head, &self.head]).await };
        let out = out?;
        let text = String::from_utf8_lossy(&out);
        let mut words = text.split('\0').filter(|w| !w.is_empty());
        let mut files = Vec::new();
        while let Some(w) = words.next() {
            files.push(if first { (w.to_string(), true) } else { (words.next()?.to_string(), w == "A") });
        }
        Some(files)
    }

    /// Files somebody worked on since `old`: changed, or changed and committed.
    /// What came with `git pull` or another branch is not this work.
    async fn worked_on(&self, old: &Tree) -> Vec<PathBuf> {
        if self.git != old.git || !same_folder(&self.root, &old.root) {
            return Vec::new();
        }
        let moved = self.head != old.head;
        // (`git reset --soft` lists files again that nobody has touched.)
        let untouched = |n: &String| moved && !old.files.contains_key(n) && self.files.get(n).and_then(Option::as_ref).is_some_and(|m| m.time < nanos(old.at));
        let mut out: Vec<String> = self.differs(old).into_iter().filter(|n| !untouched(n)).collect();
        if moved {
            let since = format!("--since=@{}", nanos(old.at) / 1_000_000_000);
            let range = if old.head.starts_with('(') { self.head.clone() } else { format!("{}..{}", old.head, self.head) };
            let named = git(&self.root, &["log", "--format=", "--name-only", "--no-renames", "-z", "--no-merges", &since, &range]).await.unwrap_or_default();
            for n in String::from_utf8_lossy(&named).split('\0').map(str::trim).filter(|n| !n.is_empty()) {
                if !old.files.contains_key(n) && !out.iter().any(|o| o == n) {
                    out.push(n.to_string());
                }
            }
        }
        out.into_iter().map(|n| self.root.join(n)).collect()
    }

    /// Something was written since `t` (while a check ran).
    fn written_since(&self, t: SystemTime) -> bool {
        self.files.values().flatten().any(|m| m.time >= nanos(t - COARSE))
    }

    /// A file that is gone and looks like a test, or a manifest that was
    /// changed: a project that has lost its checks has not always been without.
    fn lost(&self) -> (bool, Vec<String>) {
        let test = |n: &str| n.rsplit('/').next().is_some_and(|f| f.to_ascii_lowercase().contains("test") || f.to_ascii_lowercase().contains("spec"));
        let gone = self.files.iter().any(|(n, m)| m.is_none() && test(n));
        (gone, self.files.iter().filter(|(n, m)| n.ends_with("package.json") && !m.as_ref().is_some_and(|m| m.new)).map(|(n, _)| n.clone()).collect())
    }
}

// ------------------------------------------------------- what a chat has shown

/// A check that passed, and the files it saw.
struct Passed {
    step: String,
    tree: Tree,
    /// See [`Chat::acts`].
    acts: u64,
}

/// A check that went on in the background.
struct Behind {
    /// What it shows when it ends well, and the files as they stood when it
    /// began, or else when it was sent there.
    steps: Vec<(Shown, Option<Tree>)>,
    acts: u64,
    alone: bool,
    /// See [`repairs`].
    repairs: bool,
}

/// A check a command line has run.
struct Shown {
    step: String,
    /// The folder it looked at.
    place: PathBuf,
    /// Something behind it in the same line may have changed files.
    changed: bool,
}

/// Whether a line runs something, also out of a script of the project, that is there
/// to change the files it reads: a formatter, a linter that repairs. What changes then
/// is what it was run for, and the checks beside it have seen that.
fn repairs(line: actions::Command) -> bool {
    let (commands, _) = scripts::unfold(vec![line]);
    commands.iter().any(|c| c.runs.iter().flat_map(|r| effects(r, c.cwd.as_deref())).any(|e| matches!(e.only, Only::Kinds(_))))
}

/// A call that runs.
struct Running {
    acts: u64,
    acting: bool,
    since: SystemTime,
}

/// What a chat has changed since its last checks.
#[derive(Debug)]
pub struct Open {
    pub files: Vec<PathBuf>,
    /// Something may have changed that nobody can see here: the folder is too
    /// large.
    pub unseen: bool,
    /// When the work began.
    pub since: SystemTime,
}

/// Work whose last checks have not run yet.
struct Work {
    since: SystemTime,
    /// The files before its first step that acts.
    start: Option<Tree>,
    /// Files the file tools changed, wherever they lie.
    files: Vec<PathBuf>,
    /// Something ran that may have changed files.
    acted: bool,
}

#[derive(Default)]
struct Chat {
    passed: Vec<Arc<Passed>>,
    behind: HashMap<String, Behind>,
    /// Goes up when a call that acts begins and when it ends, a helper's too.
    acts: u64,
    running: HashMap<String, Running>,
    /// Calls that run checks, by name and arguments, with the files as they stood
    /// right before ([`Proofs::look`]).
    before: HashMap<String, Vec<(String, Tree)>>,
    /// Checks whose last run did not show how it went, and that line.
    masked: HashMap<String, String>,
    /// Checks that ran well while files changed, and which.
    unseen: HashMap<String, String>,
    work: Option<Work>,
    /// When it was last asked for: the oldest are forgotten.
    used: u64,
}

/// By the key of the chat; helpers work for the chat that started them. What
/// is lost when PUNI ends has to be run again.
static CHATS: LazyLock<Mutex<HashMap<String, Chat>>> = LazyLock::new(Default::default);
const MOST_CHATS: usize = 100;

fn with<R>(key: &str, f: impl FnOnce(&mut Chat) -> R) -> R {
    let mut all = CHATS.lock().unwrap_or_else(|p| p.into_inner());
    let now = all.values().map(|c| c.used).max().unwrap_or(0) + 1;
    if all.len() > MOST_CHATS && !all.contains_key(key) {
        if let Some(old) = all.iter().min_by_key(|(_, c)| c.used).map(|(k, _)| k.clone()) {
            all.remove(&old);
        }
    }
    let chat = all.entry(key.to_string()).or_default();
    chat.used = now;
    f(chat)
}

/// Whether a command ended well, by the last line about it: its own output,
/// which comes first, may say anything. `None` while it still runs.
pub(crate) fn ended_well(output: &str) -> Option<bool> {
    for l in output.lines().rev() {
        if let Some(code) = l.strip_prefix("Exit code: ") {
            return Some(code.split_whitespace().next() == Some("0"));
        }
        if l.starts_with("Process running. session_id: ") {
            return None;
        }
        if l.starts_with("Error: Command timed out; session was terminated") || l.starts_with("Error: Output silence limit reached; session was terminated") || l.starts_with("Session terminated. Reason: ") {
            return Some(false);
        }
    }
    None
}

/// The session a command goes on in.
pub(crate) fn goes_on_in(output: &str) -> Option<&str> {
    output.lines().rev().find_map(|l| l.strip_prefix("Process running. session_id: ")).and_then(|r| r.split_whitespace().next())
}

/// A question for the owner before a call runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub why: String,
    /// What "always allow in this chat" would cover.
    pub remember: Vec<String>,
}

/// What the rules say about a commit whose checks have not passed.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Refused(Violation),
    /// There is nothing to run in this project: the owner decides.
    Ask(Question),
}

/// What a chat has shown about its work. `None` ([`Proofs::of`]) when no rule
/// wants a check: then nothing is looked at.
#[derive(Debug, Clone)]
pub struct Proofs {
    key: String,
    project: PathBuf,
    workspace: PathBuf,
    /// Every command the rules want to have run, "" for the tests.
    wanted: Vec<String>,
    /// A rule wants one before work is done.
    at_end: bool,
}

impl Proofs {
    /// `key`: the chat's session key, for a helper that of its chat.
    pub fn of(guard: Option<&Guard>, key: &str, scope: &WorkspaceScope, workspace: &str) -> Option<Self> {
        let checks: Vec<Check> = guard?.rules.iter().flat_map(Rule::items).map(|it| it.check).filter(|c| matches!(c, Check::BeforeCommit(_) | Check::BeforePush(_) | Check::BeforeEnd(_))).collect();
        if checks.is_empty() {
            return None;
        }
        let at_end = checks.iter().any(|c| matches!(c, Check::BeforeEnd(_)));
        let mut wanted: Vec<String> = checks.iter().filter_map(|c| if let Check::BeforeCommit(t) | Check::BeforePush(t) | Check::BeforeEnd(t) = c { Some(line::steps_of(t)) } else { None }).flatten().collect();
        wanted.sort();
        wanted.dedup();
        Some(Self { key: key.to_string(), project: PathBuf::from(&scope.project_path), workspace: PathBuf::from(workspace), wanted, at_end })
    }

    /// Before a call runs. `acts`: it may change something.
    pub async fn begins(&self, id: &str, acts: bool) {
        let first = with(&self.key, |c| {
            c.acts += u64::from(acts);
            let acts_now = c.acts;
            c.running.insert(id.to_string(), Running { acts: acts_now, acting: acts, since: SystemTime::now() });
            acts && self.at_end && c.work.is_none()
        });
        if first {
            let since = SystemTime::now();
            let start = Tree::of(&self.project, &self.workspace).await;
            with(&self.key, |c| {
                c.work.get_or_insert(Work { since, start, files: Vec::new(), acted: false });
            });
        }
    }

    /// After a call: what it changed, and which checks it has shown to pass.
    pub async fn ended(&self, d: &Done, acts: bool, scope: &WorkspaceScope) {
        let files = d.file_edits.iter().filter_map(|e| e.get("path").and_then(Value::as_str)).map(PathBuf::from).chain(d.touched.iter().cloned());
        let (alone, since) = with(&self.key, |c| {
            let own = c.running.remove(&d.id);
            let alone = own.as_ref().is_some_and(|r| r.acts == c.acts) && !c.running.values().any(|r| r.acting);
            if acts && d.ran {
                c.acts += 1;
                if let Some(w) = c.work.as_mut() {
                    w.acted = true;
                    w.files.extend(files);
                }
            }
            (alone, own.map_or_else(SystemTime::now, |r| r.since))
        });
        let mut before = with(&self.key, |c| c.before.remove(&format!("{} {}", d.name, d.args))).unwrap_or_default();
        if !d.ran || !matches!(d.name.as_str(), "exec" | "exec_session") {
            return;
        }
        let Some(c) = actions::commands_of(&d.name, &d.args, scope).into_iter().next().filter(|_| actions::starts_command(&d.name, &d.args)) else {
            if let Some(id) = d.args.get("session_id").and_then(Value::as_str) {
                self.came_back(id, &d.output).await;
            }
            return;
        };
        let steps = line::steps(&c.text, c.dialect, c.cwd.as_deref());
        let shown: Vec<Shown> = self.wanted.iter().filter_map(|w| {
            // (The last one, when it stands there twice.)
            let i = steps.iter().rposition(|s| s.sure && s.is(w))?;
            let place = steps[i].place().unwrap_or_else(|| self.project.clone());
            let root = git_root(&place).unwrap_or_else(|| place.clone());
            Some(Shown { step: w.clone(), changed: line::changed_after(&steps, i, &root, &self.wanted), place })
        }).collect();
        match ended_well(&d.output) {
            Some(true) => {
                let masked: Vec<String> = self.wanted.iter().filter(|w| !shown.iter().any(|s| s.step == **w) && steps.iter().any(|s| s.is(w))).cloned().collect();
                let line: String = c.text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
                with(&self.key, |c| {
                    for m in masked {
                        c.unseen.remove(&m);
                        c.masked.insert(m, line.clone());
                    }
                });
                self.passed(shown, alone, since, &before).await;
            }
            Some(false) => with(&self.key, |c| shown.iter().for_each(|s| drop(c.unseen.remove(&s.step)))),
            None => {
                let Some(id) = goes_on_in(&d.output).filter(|_| !shown.is_empty()) else { return };
                let mut seen = Vec::new();
                let mut steps = Vec::new();
                for s in shown {
                    let tree = match before.iter().position(|(w, _)| *w == s.step) {
                        Some(i) => Some(before.swap_remove(i).1),
                        None => self.tree_at(&s.place, &mut seen).await,
                    };
                    steps.push((s, tree));
                }
                let repairs = repairs(c);
                with(&self.key, |c| {
                    // (The call itself has just been counted.)
                    let acts = c.acts;
                    c.behind.insert(id.to_string(), Behind { steps, acts, alone, repairs })
                });
            }
        }
    }

    /// The tree around `place`, taken once for all who ask.
    async fn tree_at(&self, place: &Path, seen: &mut Vec<Tree>) -> Option<Tree> {
        let root = git_root(place).unwrap_or_else(|| place.to_path_buf());
        if let Some(t) = seen.iter().find(|t| same_folder(&t.root, &root)) {
            return Some(t.clone());
        }
        let t = Tree::of(&root, &self.workspace).await?;
        seen.push(t.clone());
        Some(t)
    }

    /// Right before a call runs: the files as its checks find them. Where the line
    /// itself may change some in front of a check there is nothing to compare: what
    /// differs in the end may be its own work, and that the check has seen. Nor is there
    /// beside a formatter, which may be a check of the rules itself ([`repairs`]).
    async fn look(&self, name: &str, args: &Value, scope: &WorkspaceScope) {
        let Some(c) = actions::commands_of(name, args, scope).into_iter().next().filter(|_| actions::starts_command(name, args)) else { return };
        let steps = line::steps(&c.text, c.dialect, c.cwd.as_deref());
        let checks: Vec<(&String, usize)> = self.wanted.iter().filter_map(|w| steps.iter().rposition(|s| s.sure && s.is(w)).map(|i| (w, i))).collect();
        if checks.is_empty() || repairs(c) {
            return;
        }
        let (mut seen, mut before) = (Vec::new(), Vec::new());
        for (w, i) in checks {
            let place = steps[i].place().unwrap_or_else(|| self.project.clone());
            let root = git_root(&place).unwrap_or_else(|| place.clone());
            // (What stands in front of it, asked as if it stood behind.)
            let ahead: Vec<_> = std::iter::once(&steps[i]).chain(&steps[..i]).cloned().collect();
            if !line::changed_after(&ahead, 0, &root, &self.wanted) {
                before.extend(self.tree_at(&place, &mut seen).await.map(|t| (w.clone(), t)));
            }
        }
        if before.is_empty() {
            return;
        }
        with(&self.key, |c| {
            // (A call that was refused in the end never comes back for its own.)
            if c.before.len() > 8 {
                c.before.clear();
            }
            c.before.insert(format!("{name} {args}"), before);
        });
    }

    /// Whether the check `step`, which began when the files stood as at `was`, has
    /// seen them as they stand `now`. One that somebody saved meanwhile it may have
    /// read before that. What is new counts for its own (a report), and so do lock
    /// files, builds and what has changed once before while it ran: a check that writes
    /// files (snapshots, a bundle) does so after every edit, and must not have to run
    /// twice each time. A program is rather the owner's, who may well save it in two
    /// runs: only one that has changed in two before is the check's.
    async fn saw_all(&self, step: &str, was: &Tree, now: &Tree) -> bool {
        /// In how many runs of a check each file has changed.
        type Runs = HashMap<(PathBuf, String), HashMap<String, u32>>;
        static RUNS: LazyLock<Mutex<Runs>> = LazyLock::new(Default::default);
        let is_new = |n: &String| !was.files.contains_key(n) && now.files.get(n).and_then(Option::as_ref).is_some_and(|m| m.new);
        let mut changed: Vec<(String, bool)> = now.differs(was).into_iter().map(|n| { let new = is_new(&n); (n, new) }).collect();
        // The line may have committed behind the check: its lock file and its report,
        // but also what somebody saved meanwhile.
        let committed = if now.head == was.head { Some(Vec::new()) } else { now.committed_since(was).await };
        let known = committed.is_some();
        changed.extend(committed.into_iter().flatten().filter(|(n, _)| !was.files.contains_key(n)));
        changed.sort();
        changed.dedup_by(|a, b| a.0 == b.0);
        // (A report is an index.html, too.)
        let program = |n: &str| !n.ends_with(".html") && project_commands::has_programs(&[PathBuf::from(n)]);
        let saved: Vec<String> = {
            let mut all = RUNS.lock().unwrap_or_else(|p| p.into_inner());
            let runs = all.entry((now.root.clone(), step.to_string())).or_default();
            let its_own = |(n, new): &(String, bool)| {
                let times = runs.entry(n.clone()).or_default();
                *times += 1;
                super::reach::is_for_tools(n) || if program(n) { *times > 2 } else { *new || *times > 1 }
            };
            let (_, saved): (Vec<_>, Vec<_>) = changed.into_iter().partition(its_own);
            saved.into_iter().map(|(n, _)| n).collect()
        };
        if saved.is_empty() && known {
            return true;
        }
        let more = if saved.len() > 3 { format!(" and {} more", saved.len() - 3) } else { String::new() };
        let named = if saved.is_empty() { "the last commit".to_string() } else { format!("{}{more}", saved.iter().take(3).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")) };
        with(&self.key, |c| {
            c.masked.remove(step);
            c.unseen.insert(step.to_string(), named);
        });
        false
    }

    /// Keeps what has passed with the files as they stand now. When somebody
    /// else worked beside it (not `alone`), or the line itself went on to change
    /// files, what was written `since` it began may not have been seen; nor may
    /// what differs from `before`.
    async fn passed(&self, shown: Vec<Shown>, alone: bool, since: SystemTime, before: &[(String, Tree)]) {
        let mut seen = Vec::new();
        for s in shown {
            let Some(tree) = self.tree_at(&s.place, &mut seen).await else { continue };
            if !(alone && !s.changed) && tree.written_since(since) {
                continue;
            }
            // (Of a folder too large to be seen whole nobody can tell.)
            let was = before.iter().find(|(w, t)| *w == s.step && t.whole && tree.whole && !s.changed);
            if let Some((_, was)) = was {
                if !self.saw_all(&s.step, was, &tree).await {
                    continue;
                }
            }
            self.keep(s.step, tree);
        }
    }

    fn keep(&self, step: String, tree: Tree) {
        with(&self.key, |c| {
            c.masked.remove(&step);
            c.unseen.remove(&step);
            // The last few: files that are put back stand as they once did.
            if c.passed.iter().filter(|p| p.step == step).count() > 5 {
                if let Some(i) = c.passed.iter().position(|p| p.step == step) {
                    c.passed.remove(i);
                }
            }
            c.passed.push(Arc::new(Passed { step, tree, acts: c.acts }));
        });
    }

    /// Commands PUNI ran itself that passed, each with its folder.
    pub async fn ran(&self, commands: &[(String, PathBuf)]) {
        let mut shown: Vec<Shown> = Vec::new();
        for (command, folder) in commands {
            let steps = line::steps(command, actions::dialect_of(command, None), Some(folder));
            shown.extend(self.wanted.iter().filter(|w| steps.iter().any(|s| s.sure && s.is(w))).map(|w| Shown { step: w.clone(), place: folder.clone(), changed: false }));
        }
        self.passed(shown, true, SystemTime::now(), &[]).await;
    }

    /// The result of a command that had gone on in the background.
    async fn came_back(&self, id: &str, output: &str) {
        let Some(well) = ended_well(output) else { return };
        let Some((b, quiet)) = with(&self.key, |c| c.behind.remove(id).map(|b| {
            let quiet = b.acts == c.acts && !c.running.values().any(|r| r.acting);
            (b, quiet)
        })) else { return };
        if !well || !b.alone {
            return;
        }
        let mut seen = Vec::new();
        for (s, was) in b.steps {
            let Some(was) = was else { continue };
            let Some(now) = self.tree_at(&was.root, &mut seen).await else { continue };
            // An edit made meanwhile has not been checked.
            let saw_all = if quiet && !s.changed { b.repairs || self.saw_all(&s.step, &was, &now).await } else { now.same_as(&was, quiet).await };
            if saw_all {
                self.keep(s.step, now);
            }
        }
    }

    /// The automatic message about commands that ended in the background.
    pub async fn told(&self, text: &str) {
        for report in text.split("[Background command finished.").skip(1) {
            if let Some(id) = report.split("\nsession_id: ").nth(1).and_then(|r| r.split_whitespace().next()) {
                self.came_back(id, report).await;
            }
        }
    }

    /// Whether `step` has passed on the files around `folder` as they stand.
    async fn holds(&self, step: &str, folder: &Path, seen: &mut Vec<Tree>) -> bool {
        let (list, acts) = with(&self.key, |c| (c.passed.iter().rev().filter(|p| p.step == step).cloned().collect::<Vec<_>>(), c.acts));
        for p in list {
            if !path_is_within(&p.tree.root, folder) {
                continue;
            }
            let Some(now) = self.tree_at(&p.tree.root, seen).await else { continue };
            if now.same_as(&p.tree, p.acts == acts).await {
                return true;
            }
        }
        false
    }

    /// Whether a command of a rule has passed on the files as they stand, so
    /// that it need not run again. `seen`: prints taken already, for several
    /// questions one after the other.
    pub async fn has_passed(&self, command: &str, folder: &Path, seen: &mut Vec<Tree>) -> bool {
        for step in line::steps_of(command) {
            if !self.holds(&step, folder, seen).await {
                return false;
            }
        }
        true
    }

    /// What the rules say about a call that commits, asked right before it runs.
    /// `None`: it may, or it is no commit. (A call that runs a check gets the print
    /// it is compared with here: see [`Self::look`].)
    pub async fn commit(&self, rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope) -> Option<Verdict> {
        let verdict = self.verdict(rules, name, args, scope).await;
        if !matches!(verdict, Some(Verdict::Refused(_))) {
            self.look(name, args, scope).await;
        }
        verdict
    }

    async fn verdict(&self, rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope) -> Option<Verdict> {
        let mut seen = Vec::new();
        let mut absent: Vec<Waiting> = Vec::new();
        for w in line::before_commit(rules, name, args, scope) {
            if w.changed_by.is_none() && self.holds(&w.step, &w.folder, &mut seen).await {
                continue;
            }
            let root = git_root(&w.folder).unwrap_or_else(|| w.folder.clone());
            let (at, step) = (root.clone(), w.step.clone());
            let found = tokio::task::spawn_blocking(move || if step.is_empty() { project_commands::tests_below(&at) } else { project_commands::has_below(&at, &step).then(|| step.clone()) }).await.ok().flatten();
            if found.is_none() && !self.taken_away(&w.step, &root, &mut seen).await {
                absent.push(w);
                continue;
            }
            let (masked, unseen) = with(&self.key, |c| (c.masked.get(&w.step).cloned(), c.unseen.get(&w.step).cloned()));
            return Some(Verdict::Refused(missing(&w, found.as_deref(), masked.as_deref(), unseen.as_deref())));
        }
        let w = absent.first()?;
        let (what, cua) = if w.step.is_empty() { ("tests".to_string(), "test".to_string()) } else { (format!("`{}`", w.step), format!("`{}`", w.step)) };
        let said: String = w.item.line.chars().take(200).collect();
        let does = w.does();
        Some(Verdict::Ask(Question {
            why: say!("Your rule {}: “{said}” This project has no {what} to run before the {does}", "Quy tắc {} của bạn: “{said}” Dự án này không có {cua} để chạy trước khi {does}", super::actions::by_name(&w.rule)),
            remember: vec![say!("{does} without {what}", "{does} khi không có {cua}")],
        }))
    }

    /// Whether the project had this check until its files were changed: a
    /// check that was taken out is no check that never was.
    async fn taken_away(&self, step: &str, root: &Path, seen: &mut Vec<Tree>) -> bool {
        let Some(t) = self.tree_at(root, seen).await.filter(|t| t.git) else { return false };
        let (gone, manifests) = t.lost();
        if step.is_empty() && gone {
            return true;
        }
        for m in manifests {
            let Some(old) = git(&t.root, &["show", &format!("HEAD:{m}")]).await else { continue };
            if project_commands::in_package(&String::from_utf8_lossy(&old), step) {
                return true;
            }
        }
        false
    }

    /// What the work of this chat has changed since its last checks; `None`
    /// when nothing has run that could change anything.
    pub async fn open_work(&self) -> Option<Open> {
        let (start, mut files, acted, since) = with(&self.key, |c| c.work.as_ref().map(|w| (w.start.clone(), w.files.clone(), w.acted, w.since)))?;
        let mut unseen = false;
        if let Some(start) = start.filter(|_| acted || !files.is_empty()) {
            if let Some(now) = start.again(&self.workspace).await {
                unseen = !(now.whole && start.whole) || now.git != start.git;
                files.extend(now.worked_on(&start).await);
            }
        }
        let mut known = std::collections::HashSet::new();
        let files: Vec<PathBuf> = files.iter().map(|f| crate::workspaces::clean_win_path(f).replace('/', "\\")).filter(|f| known.insert(f.to_lowercase())).map(PathBuf::from).collect();
        Some(Open { files, unseen: unseen && acted, since })
    }

    /// The last checks of the work have run: what comes now is new work.
    /// `runs`: a command of the chat goes on in the background; what it writes
    /// from now on is work of the turn that gets its result.
    pub async fn settled(&self, runs: bool) {
        let since = SystemTime::now();
        let next = if runs && self.at_end { Some(Work { since, start: Tree::of(&self.project, &self.workspace).await, files: Vec::new(), acted: true }) } else { None };
        with(&self.key, |c| c.work = next);
    }
}

/// The refusal of a commit, with the way that is open.
fn missing(w: &Waiting, found: Option<&str>, masked: Option<&str>, unseen: Option<&str>) -> Violation {
    let named = !w.step.is_empty();
    let what = if named { format!("`{}`", w.step) } else { "the tests".to_string() };
    let run = found.filter(|_| !named).unwrap_or(&w.step);
    let does = w.does();
    let makes = if does == "push" { "pushes" } else { "commits" };
    let mut problem = match &w.changed_by {
        Some(c) if w.again => format!("{makes} twice in one line, and with the second what `{c}` may change behind the first, before {what} could see it"),
        Some(c) => format!("{makes} what `{c}` may change in the same line, before {what} could see it"),
        None => format!("{makes} before {what} ran well since the last change of a file"),
    };
    if let Some(m) = masked.filter(|_| w.changed_by.is_none()) {
        problem.push_str(&format!(" (the last run, `{m}`, does not show whether it passed: nothing but && or | may stand behind the check)"));
    }
    if let Some(files) = unseen.filter(|_| w.changed_by.is_none()) {
        problem.push_str(&format!(" (it ran well, but {files} changed while it ran, which it may not have seen: run it once more)"));
    }
    let one_line = if run.is_empty() { String::new() } else { format!("; or both in one line: `{run} && {} …`", w.by) };
    let how = if named || run.is_empty() { what } else { format!("the tests (`{run}`)") };
    let fix = if w.again {
        format!("make the two {makes} in two calls: run {how} and {does}; then make the change, run {how} again, put right what fails, and {does} the rest")
    } else {
        format!("run {how} first, put right what fails, then {does}{one_line}")
    };
    Violation { rule: w.rule.clone(), said: w.item.line.clone(), problem, fix, kind: Kind::Other, ..Default::default() }
}

#[cfg(test)]
#[path = "proof_tests.rs"]
mod tests;
