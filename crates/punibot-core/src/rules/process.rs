//! What a command really starts, held to the rules.
//!
//! Reading a command cannot see everything: a script puts its words together
//! while it runs, a program starts another one. Windows tells of every new
//! process of a command before it has done anything (`proc::Warden`), with
//! the command line it really has. One that breaks a rule is ended there, the
//! others go on.
//!
//! What counts is what was meant. A rule about a program alone (`Cấm lệnh:
//! python`) is meant for what the agent runs, not for what a build does
//! inside, and what a tool deletes or resets for its own work is its own
//! business: so for every process it is known whose code it runs ([`Code`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use super::actions::{command_matches, into_git, loose, reaches_branch, run_matches, Command, CODING_CLIS, FIX};
use super::beyond;
use super::checks::{Check, GitStep, Item};
use super::line;
use super::locks::{is_remote, Held};
use super::reach::{link_itself, Disk, Home, Meets, Target};
use super::text::truncate_chars;
use super::{real_path, Kind, Rule, Violation, REFUSED};
use crate::coding::command_risk::{self, Dialect, Run, BUILD_DIRS};
use crate::proc::{Born, Diary, Fate, Warden};
use crate::workspaces::{native_path, path_is_within};

/// Stopped processes told of one command at most.
const MOST_TOLD: usize = 5;
/// Processes remembered; of more than these the ones that ended are forgotten.
const MOST_KNOWN: usize = 2_000;

/// Whose code a process runs: what it starts is judged by that.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Code {
    /// The agent's: the command itself and the scripts it runs.
    Own,
    /// The project's, run by a tool: a package script, a recipe, a hook, a
    /// test, a program built from its sources.
    Project,
    /// A program or a package from elsewhere.
    Tool,
}

/// What a process must not be.
#[derive(Debug, Clone)]
enum Bar {
    /// `alone`: the pattern names a program and nothing else.
    Command { pattern: String, program: String, alone: bool },
    Branch { step: GitStep, names: Vec<String> },
    /// Puts such a file into Git.
    KeepOut(String),
    /// Deletes what the pattern names (`*`: anything not [`Place::is_spare`]).
    Delete(String),
    /// Goes online, deletes data, sets up a program: whichever it is.
    Does(fn(&Run, &str) -> bool),
    /// Installs the program of this name.
    Installs(String),
    /// A coding CLI, whose own commands and edits nobody here sees.
    HandOver,
    /// A commit, or a push, by a coding CLI: whether the check that has to come first has
    /// passed only PUNI knows. `itself`: the command is such a CLI from its first process on.
    Unchecked { push: bool, itself: bool },
}

#[derive(Debug, Clone)]
pub(super) struct Ban {
    bar: Bar,
    rule: String,
    said: String,
    /// The owner wants to be asked before.
    ask: bool,
}

/// What of the rules a process can break. `asks`: what the owner still wants
/// to be asked about, with the number of its rule. `itself`: the command is a
/// coding CLI that was let through.
pub(super) fn bans(rules: &[Rule], asks: &[(usize, Item)], itself: bool) -> Vec<Ban> {
    let items: Vec<(usize, Item, bool)> = rules
        .iter()
        .enumerate()
        .flat_map(|(i, r)| r.items().into_iter().filter(|it| !matches!(it.check, Check::Ask(_))).map(move |it| (i, it, false)))
        .chain(asks.iter().map(|(i, it)| (*i, it.clone(), true)))
        // (What is looked up or sent only under a topic was judged by the words of
        // the call. And what is only meant for one folder is left out: where a
        // process works is not always known.)
        .filter(|(_, it, _)| it.when.is_empty() && it.globs.is_empty())
        .collect();
    let mut out: Vec<Ban> = Vec::new();
    let mut binds: Option<(usize, String)> = None;
    for (i, item, ask) in items {
        let check = match &item.check {
            Check::Ask(inner) => &**inner,
            c => c,
        };
        if check.binds_work() && binds.is_none() {
            binds = Some((i, item.line.clone()));
        }
        let bar = match check {
            // (What a package manager starts inside is its own business where
            // a rule only says which one to use, `npm -> pnpm`.)
            Check::Command { pattern, instead } if instead.is_empty() && pattern.trim() != "*" => {
                let mut words = pattern.split_whitespace();
                Bar::Command { program: command_risk::program_name(&plain_name(words.next().unwrap_or(""))), alone: words.all(|t| t == "*"), pattern: pattern.clone() }
            }
            Check::Branch { step, names } => Bar::Branch { step: *step, names: names.clone() },
            Check::KeepOut(p) => Bar::KeepOut(p.clone()),
            Check::Delete(p) if p != "*/" => Bar::Delete(p.clone()),
            Check::Pages => Bar::Does(|r, _| beyond::fetches_page(r)),
            Check::Online => Bar::Does(|r, _| beyond::goes_online(r, r.cwd.as_deref())),
            Check::Download => Bar::Does(|r, _| beyond::downloads(r, r.cwd.as_deref())),
            Check::Send => Bar::Does(|r, _| beyond::sends_message(r)),
            Check::Data => Bar::Does(beyond::clears_data),
            Check::Software => Bar::Does(|r, _| beyond::sets_up(r)),
            Check::Install(p) => Bar::Installs(p.clone()),
            _ => continue,
        };
        out.push(Ban { bar, rule: rules[i].label(i + 1), said: item.line.clone(), ask });
    }
    if let Some((i, said)) = binds.filter(|_| !itself) {
        out.push(Ban { bar: Bar::HandOver, rule: rules[i].label(i + 1), said, ask: false });
    }
    out
}

/// What a coding CLI must not do by itself where a check has to have passed first
/// (`Trước khi commit`, `Trước khi push`): PUNI does that once it has. For commands that may
/// hand work over ([`may_hand_over`]); `itself`: see [`Bar::Unchecked`].
pub(super) fn unchecked(rules: &[Rule], itself: bool) -> Vec<Ban> {
    let push = |c: &Check| match c {
        Check::BeforeCommit(_) => Some(false),
        Check::BeforePush(_) => Some(true),
        _ => None,
    };
    let items = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().map(move |it| (i, it)));
    items.filter_map(|(i, it)| Some(Ban { bar: Bar::Unchecked { push: push(&it.check)?, itself }, rule: rules[i].label(i + 1), said: it.line, ask: false })).collect()
}

/// Whether a command may start a coding CLI, by its words: `claude -p x`, `npx
/// @openai/codex exec x`. (Being wrong only costs a look at its processes.)
pub(super) fn may_hand_over(command: &str) -> bool {
    let named = |w: &str| CODING_CLIS.iter().any(|c| w.strip_prefix(c).is_some_and(|r| r.is_empty() || r.starts_with('-')));
    command.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '-').any(named)
}

/// A process as far as it matters for what it starts.
#[derive(Debug, Clone)]
struct Node {
    code: Code,
    /// It runs what the project wrote down for it: `npm run x`, a hook.
    runner: bool,
    /// It only starts what it is given: `npx x`.
    launcher: bool,
    /// `python gia.py`; empty for the command itself.
    shown: String,
    /// Git's subcommand, when it is Git.
    git: String,
    /// The words of the tool it all began with, below the agent's code.
    told: String,
    program: PathBuf,
    line: String,
    ended: bool,
    /// It works by what the agent or the project wrote (see [`Meant::is_code`]).
    works: bool,
    /// A program with a window, opened for the owner, or what it started.
    window: bool,
    /// A coding CLI, or something one has started.
    cli: bool,
}

impl Node {
    fn new(code: Code) -> Self {
        Self { code, runner: false, launcher: false, shown: String::new(), git: String::new(), told: String::new(), program: PathBuf::new(), line: String::new(), ended: false, works: code != Code::Tool, window: false, cli: false }
    }

    /// Whether a tool was told to run this: `awk 'BEGIN{system("git reset
    /// --hard")}'` is no doing of awk's own.
    fn was_told(&self, pattern: &str) -> bool {
        self.code == Code::Tool && command_matches(&loose(&self.told), pattern)
    }

    /// Git, called by a name somebody made up for a command of his (`git undo`).
    fn is_alias(&self) -> bool {
        !self.git.is_empty() && !GIT_STARTS.contains(&self.git.as_str())
    }
}

/// Looks at every process of one command.
pub struct Watch {
    bans: Mutex<Vec<Ban>>,
    project: PathBuf,
    /// Files made since then are the command's own.
    since: SystemTime,
    tree: Mutex<HashMap<u32, Node>>,
    broke: Mutex<Vec<Violation>>,
    /// The files that are held meanwhile.
    held: Mutex<Option<Arc<Held>>>,
    /// What the command and all it started does, noted while it runs.
    diary: Mutex<Option<Arc<Mutex<Diary>>>>,
    /// Somebody wants to know [`Watch::ran_code`].
    asked: AtomicBool,
    ran_code: AtomicBool,
    /// The command itself has ended.
    over: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Watch {
    pub(super) fn new(bans: Vec<Ban>, project: &Path) -> Self {
        Self { bans: Mutex::new(bans), project: project.to_path_buf(), since: SystemTime::now(), tree: Mutex::default(), broke: Mutex::default(), held: Mutex::default(), diary: Mutex::default(), asked: AtomicBool::new(false), ran_code: AtomicBool::new(false), over: AtomicBool::new(false) }
    }

    /// The rules for what comes from now on.
    pub(super) fn follow(&self, bans: Vec<Ban>) {
        *lock(&self.bans) = bans;
    }

    /// Notes from now on whether code of the project runs below its tools.
    pub(super) fn note_code(&self) {
        self.asked.store(true, Ordering::SeqCst);
    }

    /// Something ran that was written for this project, or by the agent just
    /// now: a script, a test, a program built here. Not only tools.
    pub(super) fn ran_code(&self) -> bool {
        self.ran_code.load(Ordering::SeqCst)
    }

    /// The command is over; what it left running is looked at as before, but in
    /// a program it opened for the owner he works himself from now on.
    pub(super) fn command_ended(&self) {
        self.over.store(true, Ordering::SeqCst);
    }

    /// Whether something of the agent's or the project's own is among these
    /// processes: not only a tool that waits for the next build, or what was
    /// opened for the owner.
    pub(super) fn leaves_code(&self, programs: &[(u32, PathBuf)]) -> bool {
        let tree = lock(&self.tree);
        programs.iter().any(|(id, file)| match tree.get(id) {
            Some(n) => n.works && !n.window,
            // Nobody saw it start: its name tells that much.
            None => !is_installed(file, &self.project) || !matches!(code_of(&plain_name(&file.to_string_lossy()), &[]), Given::Nothing),
        })
    }

    pub(super) fn beside(&self, held: Option<Arc<Held>>) {
        held.iter().for_each(|h| self.tell(h));
        *lock(&self.held) = held;
    }

    /// Another command may be let at these files: who changed one of them then
    /// is told by what this one did as well.
    pub(super) fn tell(&self, held: &Held) {
        let diary = lock(&self.diary).clone();
        if let Some(d) = diary {
            held.follow(d);
        }
    }

    /// What the command has done until now; `None`: nobody noted it.
    pub(super) fn did_so_far(&self) -> Option<Diary> {
        let diary = lock(&self.diary).clone()?;
        let so_far = lock(&diary).clone();
        so_far.told()
    }

    pub fn is_needed(&self) -> bool {
        self.asked.load(Ordering::SeqCst) || !lock(&self.bans).is_empty()
    }

    /// Processes that run already when the watch begins: a shell somebody
    /// types into.
    pub fn knows(&self, ids: &[u32]) {
        let mut tree = lock(&self.tree);
        for id in ids {
            tree.entry(*id).or_insert_with(|| Node::new(Code::Own));
        }
    }

    /// What was stopped since this was asked last.
    pub fn take(&self) -> Vec<Violation> {
        std::mem::take(&mut *lock(&self.broke))
    }

    pub fn has_news(&self) -> bool {
        !lock(&self.broke).is_empty()
    }

    fn broken(&self, m: &Meant, parent: &Node, folder: Option<&Path>, last: bool) -> Result<Option<Violation>, NeedsFolder> {
        let bans = lock(&self.bans);
        let names: Vec<String> = m.names.iter().map(|n| command_risk::program_name(n)).collect();
        let inner = m.text.as_ref().filter(|_| m.node.code != Code::Tool);
        // Most programs are of no concern to any rule.
        if !bans.iter().any(|b| inner.is_some() || b.concerns(&names, m)) {
            return Ok(None);
        }
        let read = |name: &str| {
            let line = posix_line(std::iter::once(name).chain(m.args.iter().map(String::as_str)));
            command_risk::runs(&line, Dialect::Posix, folder).into_iter().next().map(|r| (line, r))
        };
        let own: Vec<(String, Run)> = m.names.iter().filter_map(|n| read(n)).collect();
        // What a shell of Windows does itself starts no process.
        let inside: Vec<Run> = inner.map(|(text, dialect)| command_risk::runs(text, *dialect, folder).into_iter().filter(|r| *dialect == Dialect::Posix || is_builtin(r)).collect()).unwrap_or_default();
        let held = lock(&self.held).clone();
        let place = Place { folder, last, project: &self.project, since: self.since, held: held.as_deref() };
        let itself = Node { code: m.node.code, ..parent.clone() };
        for ban in bans.iter() {
            let mut hit = None;
            for (line, run) in own.iter().filter(|_| ban.concerns(&names, m)) {
                if breaks(ban, run, line, m, parent, &place)? {
                    hit = Some(m.shown());
                    break;
                }
            }
            for run in &inside {
                if hit.is_none() && !matches!(ban.bar, Bar::HandOver) {
                    let line = posix_line(std::iter::once(run.head.text.as_str()).chain(run.args.iter().map(|a| a.text.as_str())));
                    hit = breaks(ban, run, &line, m, &itself, &place)?.then_some(line);
                }
            }
            if let Some(what) = hit {
                return Ok(Some(violation(ban, &what, parent)));
            }
        }
        Ok(None)
    }
}

impl Ban {
    /// Whether it may speak about a program of these names.
    fn concerns(&self, names: &[String], m: &Meant) -> bool {
        let is = |p: &str| names.iter().any(|n| n == p);
        match &self.bar {
            Bar::Command { program, .. } => is(program) || program.starts_with("docker") && is("docker"),
            Bar::Branch { .. } => is("git") || is("gh"),
            Bar::KeepOut(_) | Bar::Unchecked { .. } => is("git"),
            Bar::Delete(_) => is("git") || is("find") || names.iter().any(|n| DELETERS.contains(&n.as_str())),
            Bar::Does(_) | Bar::Installs(_) => m.node.code != Code::Tool,
            Bar::HandOver => m.names.iter().any(|n| CODING_CLIS.contains(&n.as_str())),
        }
    }
}

/// It takes the folder a process runs in to tell.
struct NeedsFolder;

/// Where a process works.
struct Place<'a> {
    folder: Option<&'a Path>,
    last: bool,
    project: &'a Path,
    since: SystemTime,
    held: Option<&'a Held>,
}

impl Place<'_> {
    /// `None`: it cannot be found out any more.
    fn folder(&self) -> Result<Option<&Path>, NeedsFolder> {
        if self.folder.is_none() && !self.last {
            return Err(NeedsFolder);
        }
        Ok(self.folder)
    }

    /// The user's temp folder, but not a project that lies in it.
    fn is_temp(&self, path: &Path) -> bool {
        path_is_within(&std::env::temp_dir(), path) && !path_is_within(self.project, path)
    }

    /// Nothing is lost with it: made by a build, temporary, made by this very
    /// command, or not there at all.
    fn is_spare(&self, path: &Path) -> bool {
        let text = path.to_string_lossy();
        if text.contains(['*', '?']) {
            // The folder that is swept, if it is there.
            let cut = &text[..text.find(['*', '?']).unwrap_or(0)];
            let folder = Path::new(&cut[..cut.rfind(['/', '\\']).unwrap_or(0)]);
            return !folder.exists() || self.is_made(folder);
        }
        // A server is not asked: it may be away.
        if is_remote(path) {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else { return true };
        self.is_made(path) || meta.created().is_ok_and(|t| t >= self.since)
    }

    fn is_made(&self, path: &Path) -> bool {
        let mut inner = path.components().skip(self.project.components().count());
        self.is_temp(path) || path_is_within(self.project, path) && inner.any(|c| BUILD_DIRS.contains(&c.as_os_str().to_string_lossy().to_lowercase().as_str()))
    }
}

/// Programs that delete, as [`Run::program`] spells them.
const DELETERS: &[&str] = &["remove-item", "unlink", "shred", "rimraf", "trash", "trash-put", "del-cli", "sdelete", "sdelete64", "clear-recyclebin"];

/// What a run deletes: `None` when it deletes nothing, else the paths, and
/// whether there is more than they say.
fn deletes(run: &Run, folder: Option<&Path>) -> Option<(Vec<PathBuf>, bool)> {
    let has = |o: &[&str]| run.args.iter().any(|a| o.contains(&a.text.as_str()));
    let paths = || command_risk::paths_of(run, folder);
    match run.program.as_str() {
        p if DELETERS.contains(&p) => {
            let named = paths();
            // (`xargs rm -f` may have nothing to delete. What PowerShell gets
            // from a pipe or a variable shows in the files.)
            let hidden = run.args.is_empty() && run.dialect == Dialect::Posix;
            Some((named, hidden))
        }
        "find" if has(&["-delete"]) => {
            let roots = run.args.iter().take_while(|a| !a.text.starts_with(['-', '(', '!'])).count();
            let only = Run { args: run.args[..roots].to_vec(), ..run.clone() };
            Some((command_risk::paths_of(&only, folder), roots == 0))
        }
        "git" => {
            let words = git_words(&run.args.iter().map(|a| a.text.clone()).collect::<Vec<_>>());
            match words.first().map(String::as_str) {
                Some("clean") if !has(&["-n", "--dry-run"]) => Some((Vec::new(), true)),
                Some("rm") if !has(&["--cached", "-n", "--dry-run"]) => Some((paths().into_iter().skip(1).collect(), false)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Git commands that start `git commit` as a part of what they do.
const COMMITTING: &[&str] = &["am", "cherry-pick", "commit", "merge", "pull", "rebase", "revert", "stash"];
/// Git's own commands that start others of them.
const GIT_STARTS: &[&str] = &[
    "add", "am", "archive", "bisect", "blame", "branch", "bundle", "checkout", "cherry", "cherry-pick", "citool", "clean", "clone", "commit", "credential", "describe", "diff", "diff-files", "diff-index", "diff-tree", "difftool", "fetch", "fetch-pack", "filter-branch",
    "for-each-repo", "format-patch", "fsck", "gc", "grep", "gui", "help", "hook", "index-pack", "init", "instaweb", "lfs", "log", "ls-files", "ls-remote", "maintenance", "merge", "merge-index", "merge-one-file", "mergetool", "mv", "notes", "p4", "pull", "push", "quiltimport",
    "range-diff", "read-tree", "rebase", "receive-pack", "remote", "remote-https", "remote-http", "repack", "replace", "request-pull", "rerere", "reset", "restore", "rev-list", "revert", "rm", "send-email", "send-pack", "shell", "shortlog", "show", "stash", "status",
    "submodule", "submodule--helper", "subtree", "svn", "switch", "tag", "upload-pack", "worktree",
];

/// What Git and other tools do to get their own work done: `git pull` starts
/// `git merge`, a hook puts files aside with `git stash`, a test makes a
/// repository in the temp folder. What others see (a push, a commit) is no
/// such thing.
fn own_business(run: &Run, parent: &Node, place: &Place) -> Result<bool, NeedsFolder> {
    if run.program == "git" {
        let args: Vec<String> = run.args.iter().map(|a| a.text.clone()).collect();
        let sub = git_words(&args).first().cloned().unwrap_or_default();
        if sub == "commit" && COMMITTING.contains(&parent.git.as_str()) || parent.code == Code::Tool && !parent.is_alias() && !matches!(sub.as_str(), "commit" | "push" | "send-email") {
            return Ok(true);
        }
        if parent.code == Code::Own {
            return Ok(false);
        }
        return Ok(place.folder()?.is_some_and(|f| place.is_made(&repository(run, f))));
    }
    if parent.code != Code::Own && DELETERS.contains(&run.program.as_str()) {
        return Ok(parent.code == Code::Tool || deletes(run, place.folder()?).is_some_and(|(paths, unknown)| !unknown && paths.iter().all(|p| place.is_spare(p))));
    }
    Ok(false)
}

/// The folder Git works in that was started in `folder`: `git -C <folder>`.
fn repository(run: &Run, folder: &Path) -> PathBuf {
    run.args.windows(2).find(|w| w[0].text == "-C").map_or_else(|| folder.to_path_buf(), |w| folder.join(native_path(&w[1].text)))
}

fn breaks(ban: &Ban, run: &Run, line: &str, m: &Meant, parent: &Node, place: &Place) -> Result<bool, NeedsFolder> {
    match &ban.bar {
        Bar::Command { pattern, alone: true, .. } if parent.code != Code::Own && !parent.was_told(pattern) => Ok(false),
        // (Git Bash's `rm` without a word: they were kept from Windows.)
        Bar::Command { pattern, .. } => Ok((run_matches(run, pattern) || run.args.is_empty() && DELETERS.contains(&run.program.as_str()) && is_msys(&m.node.program)) && (parent.was_told(pattern) || !own_business(run, parent, place)?)),
        Bar::Branch { step, names } => {
            if !matches!(run.program.as_str(), "git" | "gh") {
                return Ok(false);
            }
            let folder = place.folder()?;
            let c = Command::new(line.to_string(), true, folder.map(Path::to_path_buf), Dialect::Posix);
            Ok(folder.is_some() && reaches_branch(&c, *step, names).is_some() && !own_business(run, parent, place)?)
        }
        // `git init && git add .`: only now there is a repository to ask. (What
        // a merge or a rebase commits was in there before.)
        Bar::KeepOut(p) => {
            let args: Vec<String> = run.args.iter().map(|a| a.text.clone()).collect();
            let sub = git_words(&args).first().cloned().unwrap_or_default();
            if !matches!(sub.as_str(), "add" | "stage" | "update-index" | "commit") || sub == "commit" && COMMITTING.contains(&parent.git.as_str()) {
                return Ok(false);
            }
            let Some(folder) = place.folder()? else { return Ok(false) };
            let c = [Command::new(line.to_string(), true, Some(folder.to_path_buf()), Dialect::Posix)];
            Ok(into_git(p, &ban.said, &c, &Disk::default(), &Home::new(&place.project.to_string_lossy())).is_some())
        }
        Bar::Delete(_) if parent.code == Code::Tool || deletes(run, None).is_none() => Ok(false),
        Bar::Delete(p) => {
            let (paths, unknown) = deletes(run, place.folder()?).unwrap_or_default();
            // A folder with such a file in it goes whole or not at all.
            let below = |x: &Path| place.held.is_some_and(|h| h.holds_below(x, &ban.said));
            if p == "*" || p == super::checks::DATA {
                let passes = |x: &Path| p != "*" && super::locks::is_left_behind(x);
                return Ok(unknown || paths.iter().any(|x| !place.is_spare(x) && !passes(x)));
            }
            let home = Home::new(&place.project.to_string_lossy());
            let named = Target::new(p, &ban.said, &home);
            // (Of a link the link itself goes, and nothing it leads to.)
            let at = |x: &Path| link_itself(x).unwrap_or_else(|| real_path(x));
            Ok(paths.iter().any(|x| (is_remote(x) || x.exists()) && (named.meets(&at(x)) != Meets::No || below(x))))
        }
        // (What a tool of the project fetches for itself is its own business.)
        Bar::Installs(p) => Ok(parent.code != Code::Tool && super::checks::installs(run, p)),
        Bar::Does(it) => {
            if parent.code == Code::Tool || !it(run, line) {
                return Ok(false);
            }
            // Whose server a remote is only the repository tells.
            if run.program == "git" && run.cwd.is_none() {
                if let Some(folder) = place.folder()? {
                    if !it(&Run { cwd: Some(folder.to_path_buf()), ..run.clone() }, line) {
                        return Ok(false);
                    }
                }
            }
            Ok(!own_business(run, parent, place)?)
        }
        Bar::HandOver => Ok(m.names.iter().any(|n| CODING_CLIS.contains(&n.as_str()))),
        // (What Git does inside a pull is its own business, and with `commit-tree` some of
        // them only note how the files stood: it is on no branch.)
        Bar::Unchecked { push, itself } => {
            if !(*itself || parent.cli) || GIT_STARTS.contains(&parent.git.as_str()) || run.args.iter().any(|a| a.text == "commit-tree") {
                return Ok(false);
            }
            let at = repository(run, place.folder()?.unwrap_or(place.project));
            Ok(!place.is_made(&at) && if *push { line::pushes(run, &at) } else { line::commits(run, &at, &|| Vec::new()) })
        }
    }
}

fn violation(ban: &Ban, what: &str, parent: &Node) -> Violation {
    let what = crate::tools::redact::redact(&truncate_chars(what, 160));
    let by = if parent.shown.is_empty() { "the command".to_string() } else { format!("`{}`", truncate_chars(&parent.shown, 80)) };
    let more = match &ban.bar {
        Bar::HandOver => ": a coding CLI, whose own commands and edits this rule cannot check".to_string(),
        Bar::Unchecked { push, .. } => format!(": a coding CLI does not {} by itself under this rule, for a check has to pass first", if *push { "push" } else { "commit" }),
        Bar::KeepOut(p) if p == super::checks::SECRETS => ": with it a key or a password may get into Git".to_string(),
        Bar::KeepOut(p) => format!(": with it a file this rule keeps out of Git ({}) may get in", super::names::shown(p)),
        _ => String::new(),
    };
    let fix = match (ban.ask, &ban.bar) {
        (true, _) => format!("run `{what}` as a command of its own, so that the owner can be asked first"),
        (_, Bar::HandOver) => "do the work with PUNI's own tools, which the rules check".to_string(),
        (_, Bar::Unchecked { push, .. }) => format!("look at what it has changed, run the check, and {} yourself with exec once it has passed", if *push { "push" } else { "commit" }),
        (_, Bar::KeepOut(_)) => "name the other files in git add, or put this one into .gitignore".to_string(),
        (_, Bar::Branch { .. }) => "work on a branch of its own and tell the user it is ready there".to_string(),
        _ => FIX.to_string(),
    };
    Violation { rule: ban.rule.clone(), problem: format!("{by} started `{what}`{more}; it was stopped before it did anything, the rest went on"), quote: what, fix, said: ban.said.clone(), kind: if ban.ask || matches!(ban.bar, Bar::Unchecked { .. }) { Kind::Other } else { Kind::Words } }
}

/// What the model is told of something that was stopped in the middle of a
/// step (it begins as every refusal does), or done and undone.
pub(super) fn told(v: &Violation, undone: bool) -> String {
    let said = if v.said.trim().is_empty() { String::new() } else { format!(" (\"{}\")", truncate_chars(v.said.trim(), 300)) };
    let last = if v.kind == Kind::Other { "" } else { " Do not try another way around the rule." };
    let first = if undone { "Undone: this breaks the owner's " } else { REFUSED };
    format!("{first}{}{said}: {}. Fix: {}.{last}", v.rule, v.problem.trim_end_matches('.'), v.fix.trim_end_matches('.'))
}

impl Warden for Watch {
    fn born(&self, p: &Born, last: bool) -> Fate {
        if works_elsewhere(&p.line) || works_elsewhere(&p.program.to_string_lossy()) {
            if let Some(d) = &*lock(&self.diary) {
                lock(d).elsewhere = true;
            }
        }
        let mut tree = lock(&self.tree);
        let first = tree.is_empty();
        let parent = tree.get(&p.parent).cloned().unwrap_or_else(|| Node::new(if first { Code::Own } else { Code::Tool }));
        if tree.len() >= MOST_KNOWN {
            tree.retain(|id, n| !n.ended || *id == p.parent);
        }
        // What the owner does in the editor that was opened for him.
        if parent.window && self.over.load(Ordering::SeqCst) {
            tree.insert(p.pid, Node { window: true, ..Node::new(Code::Tool) });
            return Fate::Go;
        }
        if is_copy(p, &parent) {
            tree.insert(p.pid, Node { ended: false, ..parent });
            return Fate::Go;
        }
        let m = Meant::of(&p.program, &p.line, &parent, &self.project, || p.folder.clone().or_else(|| crate::proc::folder(p.parent)));
        // A script of the project or of one of its packages: the folder tells.
        if parent.runner && m.handed && p.folder.is_none() && !last {
            return Fate::Wait;
        }
        // (The command itself was judged by its text.)
        match if first { Ok(None) } else { self.broken(&m, &parent, p.folder.as_deref(), last) } {
            Err(NeedsFolder) => return Fate::Wait,
            Ok(Some(v)) => {
                let mut broke = lock(&self.broke);
                if broke.len() < MOST_TOLD && !broke.iter().any(|b| b.rule == v.rule && b.quote == v.quote) {
                    broke.push(v);
                }
                return Fate::End;
            }
            Ok(None) => {}
        }
        let is_code = m.is_code(&parent);
        if !first && is_code {
            self.ran_code.store(true, Ordering::SeqCst);
        }
        let (works, window) = (is_code || m.node.works, parent.window || m.is_for_owner(&self.project));
        let cli = parent.cli || m.names.iter().any(|n| CODING_CLIS.contains(&n.as_str()));
        let shown = if first { String::new() } else { m.shown() };
        let told = match (m.node.code, parent.code) {
            (Code::Tool, Code::Tool) => parent.told,
            (Code::Tool, _) => split_line(&p.line).join(" "),
            _ => String::new(),
        };
        tree.insert(p.pid, Node { shown, told, works, window, cli, ..m.node });
        Fate::Go
    }

    fn ended(&self, pid: u32) {
        if let Some(n) = lock(&self.tree).get_mut(&pid) {
            n.ended = true;
        }
    }

    fn diary(&self, its: Arc<Mutex<Diary>>) {
        *lock(&self.diary) = Some(its);
        let held = lock(&self.held).clone();
        held.iter().for_each(|h| self.tell(h));
    }
}

/// A shell makes copies of itself to start things, and Git's `bin\bash.exe` and
/// `cmd\git.exe` only start the real one. A command for cmd.exe runs in a
/// second one below the first (`exec_sessions::in_second_cmd`).
fn is_copy(p: &Born, parent: &Node) -> bool {
    let name = |x: &Path| plain_name(&x.to_string_lossy());
    let words = |l: &str| split_line(l).into_iter().skip(1).collect::<Vec<_>>();
    let second = || name(&p.program) == "cmd" && cmd_text(&p.line).is_some_and(|t| parent.line.contains(&crate::exec_sessions::in_second_cmd(&t)));
    !p.line.is_empty() && name(&p.program) == name(&parent.program) && (p.line == parent.line || words(&p.line) == words(&parent.line) || second())
}

/// A program of Git Bash's own.
fn is_msys(program: &Path) -> bool {
    let p = program.to_string_lossy().replace('\\', "/").to_lowercase();
    p.contains("/usr/bin/")
}

// ------------------------------------------------------------- what is meant

/// What people mean by a command line: `node …\npm-cli.js publish` is `npm
/// publish`, `python -m pip install x` is `pip install x`.
struct Meant {
    /// The program, and other names it goes by.
    names: Vec<String>,
    args: Vec<String>,
    node: Node,
    /// It runs text it was given on its command line or as its input.
    handed: bool,
    /// ... or a file of the project, or it was built there.
    written: bool,
    /// The text cmd.exe or PowerShell runs, a shell in WSL, or somebody else
    /// for it (see [`ELSEWHERE`], [`TERMINALS`]).
    text: Option<(String, Dialect)>,
}

impl Meant {
    fn shown(&self) -> String {
        posix_line(self.names.first().map(String::as_str).into_iter().chain(self.args.iter().map(String::as_str)))
    }

    /// `near`: the folder it runs in, or the one its parent stands in.
    fn of(program: &Path, line: &str, parent: &Node, project: &Path, near: impl Fn() -> Option<PathBuf>) -> Self {
        let mut args = split_line(line);
        if !args.is_empty() {
            args.remove(0);
        }
        let image = plain_name(&program.to_string_lossy());
        let (mut text, mut given, mut ours) = (None, false, false);
        // Whoever the code comes from; what the agent runs directly is its own.
        let written = |by: Code| if by == Code::Own { Code::Own } else { Code::Project };
        // Text handed over on the command line, or typed in. A package script or
        // a hook comes as text for a shell.
        let shell = SHELLS.contains(&image.as_str());
        let handed = || match parent.runner && shell {
            true if near().is_some_and(|f| f.components().any(|c| c.as_os_str().eq_ignore_ascii_case("node_modules"))) => Code::Tool,
            true => written(parent.code),
            false => parent.code,
        };
        let (names, code) = match code_of(&image, &args) {
            Given::Text(at) => {
                text = match image.as_str() {
                    "cmd" => cmd_text(line).map(|t| (batch_text(&t, near().as_deref(), project).unwrap_or(t), Dialect::Cmd)),
                    "powershell" => powershell_text(&args, at).map(|t| (t, Dialect::PowerShell)),
                    _ => None,
                };
                given = true;
                (vec![image], handed())
            }
            Given::Script(at) => {
                let path = full(&args[at], near().as_deref());
                // (`Scripts\pip.exe` is a Python script to python.exe.)
                let low = args[at].to_ascii_lowercase();
                if is_installed(&path, project) || image == "python" && (low.ends_with(".exe") || low.ends_with("-script.py")) {
                    let names = names_of(&path);
                    args.drain(..=at);
                    let code = code_of_program(&names, &args, parent);
                    (names, code)
                } else {
                    if image == "powershell" {
                        text = script_text(&path).map(|t| (t, Dialect::PowerShell));
                    }
                    ours = true;
                    (vec![image], written(parent.code))
                }
            }
            Given::Module(at) => {
                let file = full(&args[at].replace('.', "/"), near().as_deref());
                if file.with_extension("py").is_file() || file.join("__main__.py").is_file() {
                    ours = true;
                    (vec![image], written(parent.code))
                } else {
                    let names = vec![args[at].split('.').next().unwrap_or("").to_ascii_lowercase()];
                    args.drain(..=at);
                    let code = code_of_program(&names, &args, parent);
                    (names, code)
                }
            }
            Given::Nothing => {
                // `busybox rm x` is `rm x`, `git-push.exe` is `git push`.
                if image == "busybox" && !args.is_empty() {
                    (vec![args.remove(0).to_ascii_lowercase()], parent.code)
                } else if image == "wsl" {
                    // What starts in there is no process of Windows.
                    let values = |a: &str| matches!(a, "-d" | "--distribution" | "-u" | "--user" | "--cd");
                    let at = (0..args.len()).find(|i| !args[*i].starts_with('-') && (*i == 0 || !values(&args[*i - 1])));
                    text = at.map(|i| (posix_line(args[i..].iter().map(String::as_str)), Dialect::Posix));
                    (vec![image], parent.code)
                } else if ELSEWHERE.contains(&image.as_str()) || TERMINALS.contains(&image.as_str()) {
                    let near = near();
                    let scripts = args.iter().map(|a| full(a, near.as_deref())).filter(|p| is_shell_script(p) && !is_installed(p, project)).filter_map(|p| script_text(&p));
                    // (Any of its words may be the first one of the command.)
                    let lines: Vec<String> = (0..args.len().min(40)).map(|i| args[i..].join(" ").replace('\\', "/")).chain(scripts).collect();
                    text = Some((lines.join("\n"), Dialect::Posix));
                    (vec![image], parent.code)
                } else if let Some(sub) = image.strip_prefix("git-").filter(|s| !s.starts_with("remote") && *s != "lfs") {
                    args.insert(0, sub.to_string());
                    (vec!["git".to_string()], Code::Tool)
                } else {
                    let names = vec![image];
                    let built = !program.as_os_str().is_empty() && !is_installed(program, project) && (path_is_within(project, program) || path_is_within(&std::env::temp_dir(), program));
                    ours = built;
                    let code = if built { Code::Project } else { code_of_program(&names, &args, parent) };
                    (names, code)
                }
            }
        };
        let is = |list: &[&str]| names.iter().any(|n| list.contains(&n.as_str()));
        let git = if is(&["git"]) { git_words(&args).into_iter().next().unwrap_or_default() } else { String::new() };
        let node = Node { runner: is(RUNNERS), launcher: is(LAUNCHERS) && !ours, git, program: program.to_path_buf(), line: line.to_string(), ..Node::new(code) };
        Self { names, args, node, handed: given, written: ours, text }
    }

    /// Whether this is a program with a window the owner works in: an editor, a
    /// browser, a terminal without a command in it. Not one that runs scripts,
    /// nor one of Windows' own, which start what they are told to.
    fn is_for_owner(&self, project: &Path) -> bool {
        const RUN_SCRIPTS: &[&str] = &["electron", "nw", "javaw", "nircmd"];
        let (program, name) = (&self.node.program, self.names.first().map_or("", String::as_str));
        let folders = program.to_string_lossy().replace('\\', "/").to_lowercase();
        let terminal = TERMINALS.contains(&name);
        (terminal || self.node.code == Code::Tool)
            && !RUN_SCRIPTS.contains(&name)
            && !name.starts_with("autohotkey")
            && !folders.contains("/windows/")
            && !folders.contains("/node_modules/")
            && !path_is_within(project, program)
            && (!terminal || self.args.iter().all(|a| a.starts_with('-') || Path::new(a).is_dir()))
            && has_window(program)
    }

    /// See [`Watch::ran_code`]. A shell that only starts programs is none.
    fn is_code(&self, parent: &Node) -> bool {
        /// They run the project's code in themselves.
        const INSIDE: &[&str] = &["gulp", "grunt", "rake", "tox", "nox", "pytest", "unittest", "jest", "vitest", "mocha", "ava", "playwright", "cypress", "phpunit", "rspec", "behave", "karma"];
        /// They do to files what a script tells them.
        const HANDS: &[&str] = &["cp", "mv", "rm", "sed", "tee", "dd", "install", "truncate", "touch", "ln", "patch", "curl", "wget", "tar", "unzip", "7z", "rsync", "robocopy", "xcopy", "shred", "unlink", "rimraf", "del-cli", "cpx", "copyfiles", "shx", "ncp"];
        let is = |list: &[&str]| self.names.iter().any(|n| list.contains(&n.as_str()));
        if self.node.code == Code::Tool {
            return parent.code != Code::Tool && is(HANDS);
        }
        let shell = is(SHELLS);
        // npm's `npx` asks node where things lie before it starts anything:
        // below a launcher only code counts that the launcher was given.
        let bare = |t: &str| t.chars().filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '\\')).collect::<String>();
        let asks_itself = || parent.launcher && self.args.iter().max_by_key(|a| a.len()).is_some_and(|a| !bare(&parent.line).contains(&bare(a)));
        let handed = self.handed && !asks_itself();
        if self.written || handed && !shell || is(INSIDE) {
            return true;
        }
        if !handed {
            return false;
        }
        // What the shell does itself: `echo x > file`, `copy a b`.
        let text = self.text.clone().or_else(|| self.args.windows(2).find(|w| w[0].starts_with('-') && w[0].ends_with('c')).map(|w| (w[1].clone(), Dialect::Posix)));
        text.is_none_or(|(t, d)| command_risk::runs(&t, d, None).iter().any(|r| !r.writes.is_empty() || is_builtin(r) && r.program != "write-output"))
    }
}

const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "cmd", "powershell"];

/// Programs that have something started by somebody who is not in the job:
/// Task Scheduler, WMI, the desktop. Their words are all there is to see of it.
const ELSEWHERE: &[&str] = &["schtasks", "at", "wmic", "sc", "runas", "psexec", "psexec64", "explorer", "pcalua"];

/// Whether a command line has its work done by a program that runs all the time
/// or that Windows starts: a container, the daemon of a build tool, Excel, a
/// download service. What that one writes is counted for nobody here.
pub(super) fn works_elsewhere(line: &str) -> bool {
    has_a_word_of(line, &["gradle", "gradlew", "mvnd", "bazel", "dotnet", "msbuild"]) || is_handed_on(line)
}

/// ... and by one that does whatever it is told, with any file of this PC: a
/// script in WSL, a task. (The daemon of a build tool builds.)
pub(super) fn is_handed_on(line: &str) -> bool {
    has_a_word_of(line, &["docker", "podman", "wsl", "pm2", "schtasks", "scheduledtask", "wmic", "wmimethod", "cimmethod", "bitsadmin", "bitstransfer", "comobject", "win32com", "cscript", "wscript"])
}

fn has_a_word_of(line: &str, words: &[&str]) -> bool {
    line.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| words.contains(&w))
}

/// Windows for a shell. The one that is open already may take over what they
/// are given, so their words are read as well.
const TERMINALS: &[&str] = &["wt", "windowsterminal", "mintty", "git-bash", "git-cmd", "conemu", "conemu64", "alacritty", "wezterm", "wezterm-gui"];

/// Program files made for windows, not for a console: each is looked at once.
static WINDOWED: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);

fn has_window(program: &Path) -> bool {
    let known = lock(&WINDOWED).as_ref().and_then(|k| k.get(program).copied());
    known.unwrap_or_else(|| {
        let is = crate::proc::made_for_windows(program);
        lock(&WINDOWED).get_or_insert_with(HashMap::new).insert(program.to_path_buf(), is);
        is
    })
}

/// Programs that only start what they are given: that is the doing of whoever
/// called them.
const LAUNCHERS: &[&str] = &[
    "env", "xargs", "find", "timeout", "nohup", "nice", "time", "stdbuf", "setsid", "sudo", "doas", "gsudo", "winpty", "watch", "parallel", "script", "npx", "pnpx", "bunx", "uvx", "tsx", "ts-node", "cross-env", "cross-env-shell",
    "dotenv", "dotenvx", "env-cmd", "concurrently", "npm-run-all", "run-p", "run-s", "start-server-and-test", "nodemon", "watchexec",
];

/// Programs that run what the project wrote down for them.
const RUNNERS: &[&str] = &["npm", "pnpm", "yarn", "bun", "composer", "make", "gmake", "mingw32-make", "nmake", "just", "task", "ninja", "gulp", "grunt", "rake", "tox", "nox", "git", "husky", "cargo", "go", "dotnet", "gradle", "mvn"];

/// Those of them whose own children are already the project's doing: a line
/// of a recipe without a shell, a test.
const PROJECTS: &[&str] = &["make", "gmake", "mingw32-make", "nmake", "just", "task", "gulp", "grunt", "rake", "tox", "nox", "pytest", "unittest", "jest", "vitest", "mocha", "ava", "playwright", "cypress", "phpunit", "rspec", "behave", "karma"];

fn code_of_program(names: &[String], args: &[String], parent: &Node) -> Code {
    let is = |list: &[&str]| names.iter().any(|n| list.contains(&n.as_str()));
    let runs = is(&["uv", "poetry", "pipenv", "pdm", "hatch", "rye", "conda", "mamba", "pipx"]) && args.iter().find(|a| !a.starts_with('-')).is_some_and(|a| a == "run");
    match () {
        _ if runs || is(LAUNCHERS) => parent.code,
        _ if is(PROJECTS) => Code::Project,
        _ => Code::Tool,
    }
}

/// Where an interpreter takes its code from.
enum Given {
    /// The command line itself (behind the word at this place), or its input.
    Text(usize),
    Script(usize),
    /// `python -m pip`
    Module(usize),
    /// It is no interpreter.
    Nothing,
}

fn code_of(image: &str, args: &[String]) -> Given {
    // Options whose next word is a value.
    let valued: &[&str] = match image {
        "bash" | "sh" | "zsh" | "dash" | "ksh" => &["-o", "+o", "-O", "+O", "--rcfile", "--init-file"],
        "python" => &["-W", "-X"],
        "node" => &["-r", "--require", "--import", "--loader", "--experimental-loader", "-C", "--conditions"],
        "ruby" => &["-r", "-I"],
        "php" => &["-d", "-c"],
        "perl" | "lua" | "deno" | "bun" | "rscript" | "osascript" | "wscript" | "cscript" | "cmd" | "powershell" => &[],
        _ => return Given::Nothing,
    };
    if image == "cmd" {
        return Given::Text(0);
    }
    let mut i = 0;
    while let Some(a) = args.get(i) {
        let low = a.to_ascii_lowercase();
        if image == "powershell" {
            // Any beginning of a parameter's name does.
            let is = |full: &str, least: usize| low.len() >= least && full.starts_with(&low);
            match () {
                _ if is("-configurationname", 4) || is("-executionpolicy", 3) || low == "-ep" || is("-windowstyle", 2) || is("-outputformat", 2) || is("-inputformat", 3) || is("-version", 2) || is("-workingdirectory", 4) || low == "-wd" => i += 1,
                _ if is("-command", 2) || is("-encodedcommand", 2) || low == "-ec" => return Given::Text(i),
                _ if is("-file", 2) => return if i + 1 < args.len() { Given::Script(i + 1) } else { Given::Text(i) },
                _ if low.starts_with('-') => {}
                _ if low.ends_with(".ps1") => return Given::Script(i),
                _ => return Given::Text(i),
            }
            i += 1;
            continue;
        }
        if image == "bun" || image == "deno" {
            // Their own commands: `bun install`, `deno task`.
            return match low.as_str() {
                "-e" | "--eval" | "-p" | "eval" => Given::Text(i),
                "run" | "test" if args.get(i + 1).is_some_and(|n| n.contains(['.', '/', '\\'])) => Given::Script(i + 1),
                l if !l.starts_with('-') && l.contains(['.', '/', '\\']) => Given::Script(i),
                _ => Given::Nothing,
            };
        }
        if low == "-" {
            return Given::Text(i);
        }
        if let Some(flags) = a.strip_prefix('-').filter(|f| !f.is_empty()) {
            let long = match flags.strip_prefix('-') {
                Some(l) => l == "eval" || l == "print" || l.starts_with("eval=") || l.starts_with("print="),
                None => false,
            };
            // `-lc`, `-pe`, `-Im`: letters in one word.
            let letters: String = if flags.starts_with('-') { String::new() } else { flags.chars().take_while(|c| c.is_ascii_alphabetic()).collect() };
            let has = |set: &str| letters.contains(|c| set.contains(c));
            match image {
                "python" => {
                    if let Some(at) = letters.find(['c', 'm', 'W', 'X']) {
                        match letters.as_bytes()[at] {
                            b'c' => return Given::Text(i),
                            b'm' if i + 1 < args.len() => return Given::Module(i + 1),
                            _ => {}
                        }
                    }
                }
                "bash" | "sh" | "zsh" | "dash" | "ksh" if has("c") => return Given::Text(i),
                "node" if long || matches!(flags, "e" | "p" | "pe" | "i") => return Given::Text(i),
                "perl" | "ruby" | "lua" | "rscript" | "osascript" if has("eE") => return Given::Text(i),
                "php" if flags == "r" => return Given::Text(i),
                _ => {}
            }
            i += 1 + usize::from(valued.contains(&a.as_str()));
            continue;
        }
        if valued.contains(&a.as_str()) {
            i += 2;
            continue;
        }
        if matches!(image, "wscript" | "cscript") && a.starts_with("//") {
            i += 1;
            continue;
        }
        return Given::Script(i);
    }
    Given::Text(args.len())
}

/// The words of a command line as programs take them apart.
fn split_line(line: &str) -> Vec<String> {
    let mut chars = line.trim_start().chars().peekable();
    let mut out = Vec::new();
    // The program: only quotes count there.
    let (mut word, mut quoted) = (String::new(), false);
    while let Some(c) = chars.next_if(|c| quoted || !c.is_whitespace()) {
        if c == '"' {
            quoted = !quoted;
        } else {
            word.push(c);
        }
    }
    if word.is_empty() && chars.peek().is_none() {
        return out;
    }
    out.push(word);
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return out;
        }
        let (mut word, mut quoted) = (String::new(), false);
        loop {
            let mut slashes = 0;
            while chars.next_if_eq(&'\\').is_some() {
                slashes += 1;
            }
            match chars.peek().copied() {
                Some('"') => {
                    chars.next();
                    word.push_str(&"\\".repeat(slashes / 2));
                    if slashes % 2 == 1 || quoted && chars.next_if_eq(&'"').is_some() {
                        word.push('"');
                    } else {
                        quoted = !quoted;
                    }
                }
                Some(c) if quoted || !c.is_whitespace() => {
                    chars.next();
                    word.push_str(&"\\".repeat(slashes));
                    word.push(c);
                }
                _ => {
                    word.push_str(&"\\".repeat(slashes));
                    break;
                }
            }
        }
        out.push(word);
    }
}

/// Words as a line of a POSIX shell that reads back as these words.
fn posix_line<'a>(words: impl Iterator<Item = &'a str>) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@+,%".contains(c);
    let word = |w: &str| match w {
        w if !w.is_empty() && w.chars().all(plain) => w.to_string(),
        // An option has to stay one: only its name counts.
        w if w.starts_with('-') && w.len() > 1 => w.chars().map(|c| if plain(c) { c } else { '_' }).collect(),
        w => format!("'{}'", w.replace('\'', r"'\''")),
    };
    words.map(word).collect::<Vec<_>>().join(" ")
}

/// A program's name as people say it: without folder and ending, one spelling
/// for every version of an interpreter.
fn plain_name(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase();
    let base = [".exe", ".cmd", ".bat", ".com", ".ps1", ".js", ".cjs", ".mjs", ".py", ".sh"].iter().find_map(|e| base.strip_suffix(e)).unwrap_or(&base);
    let base = base.strip_suffix("-script").unwrap_or(base);
    let version = |rest: &str| rest.chars().all(|c| c.is_ascii_digit() || c == '.');
    match base {
        "py" | "pythonw" | "pypy" | "pypy3" => "python",
        "nodejs" => "node",
        "pwsh" => "powershell",
        b if b.strip_prefix("python").is_some_and(version) => "python",
        b if b.strip_prefix("pip").is_some_and(version) => "pip",
        b => b,
    }
    .to_string()
}

/// The names a script of an installed program goes by:
/// `…\node_modules\@openai\codex\bin\codex.js` is `codex`.
fn names_of(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let short = |n: &str| ["-cli", "-code", "-ai"].iter().find_map(|e| n.strip_suffix(e)).unwrap_or(n).to_string();
    let stem = plain_name(&text);
    let package = ["/node_modules/", "/site-packages/"].iter().find_map(|m| text.rsplit_once(m)).map(|(_, rest)| {
        let mut parts = rest.split('/');
        let first = parts.next().unwrap_or("");
        if first.starts_with('@') { parts.next().unwrap_or("") } else { first }.to_string()
    });
    // What a file is called when it says nothing: then its package does. (npm
    // brings `npx`, which is another program to a rule about `npm`.)
    let vague = matches!(stem.as_str(), "cli" | "index" | "main" | "__main__" | "bin" | "run" | "start" | "app" | "entry");
    let name = if vague { package.unwrap_or_default() } else { stem.clone() };
    let mut out: Vec<String> = [short(&name), name].into_iter().filter(|n| !n.is_empty()).collect();
    out.dedup();
    if out.is_empty() {
        out.push(stem);
    }
    out
}

/// `raw` as Windows reaches it, seen from `near`.
fn full(raw: &str, near: Option<&Path>) -> PathBuf {
    let p = PathBuf::from(native_path(raw.trim_start_matches("file:///")));
    match near {
        Some(n) if p.is_relative() && !raw.starts_with('/') => n.join(p),
        _ => p,
    }
}

/// Whether code lies where programs and packages are installed, not where
/// people write it.
fn is_installed(path: &Path, project: &Path) -> bool {
    const PACKAGES: &[&str] = &["node_modules", "site-packages", "dist-packages", ".venv", "venv", ".yarn", ".pnpm"];
    const SYSTEM: &[&str] = &["program files", "program files (x86)", "programdata", "windows", "appdata", ".cargo", ".rustup", ".dotnet", "scoop", "usr", "mingw32", "mingw64", "ucrt64", "clang64"];
    let names = |p: &Path, list: &[&str]| p.components().any(|c| list.contains(&c.as_os_str().to_string_lossy().to_lowercase().as_str()));
    let temp = std::env::temp_dir();
    if let Some(home) = [project, &temp].into_iter().find(|h| path_is_within(h, path)) {
        let inner: PathBuf = path.components().skip(home.components().count()).collect();
        return names(&inner, PACKAGES);
    }
    names(path, PACKAGES) || names(path, SYSTEM)
}

/// The words of a Git command from its subcommand on, options left out.
pub(super) fn git_words(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        if out.is_empty() && matches!(a.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" | "--config-env") {
            i += 1;
        } else if !a.starts_with('-') {
            out.push(a.clone());
        }
    }
    out
}

/// Whether a command is done by the shell itself: a cmdlet, or what `del` and
/// `rd` are called there.
fn is_builtin(r: &Run) -> bool {
    const VERBS: &[&str] = &["add", "clear", "copy", "disable", "enable", "expand", "export", "format", "import", "install", "invoke", "mount", "move", "new", "out", "publish", "push", "register", "remove", "rename", "reset", "restart", "restore", "resume", "send", "set", "start", "stop", "suspend", "uninstall", "unregister", "update", "write"];
    r.program.split_once('-').is_some_and(|(verb, _)| VERBS.contains(&verb)) && !r.head.text.contains(['/', '\\'])
}

/// What cmd.exe was given to run: all that stands behind `/c` or `/k`.
fn cmd_text(line: &str) -> Option<String> {
    let line = line.trim_start();
    let end = match line.strip_prefix('"') {
        Some(rest) => rest.find('"')? + 2,
        None => line.find(char::is_whitespace)?,
    };
    let rest = &line[end..];
    let low = rest.to_ascii_lowercase();
    let at = ["/c", "/k"].iter().filter_map(|s| low.find(s)).min()? + 2;
    let text = rest[at..].trim();
    let bare = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(text);
    (!bare.trim().is_empty()).then(|| bare.to_string())
}

/// The commands of the batch file a text starts with, together with it.
fn batch_text(text: &str, near: Option<&Path>, project: &Path) -> Option<String> {
    let first = split_line(text).into_iter().next()?;
    let low = first.to_ascii_lowercase();
    let path = full(&first, near);
    if !low.ends_with(".bat") && !low.ends_with(".cmd") || is_installed(&path, project) {
        return None;
    }
    script_text(&path).map(|t| format!("{text}\n{t}"))
}

/// What PowerShell was given behind the word at `at`.
fn powershell_text(args: &[String], at: usize) -> Option<String> {
    let word = args.get(at)?.to_ascii_lowercase();
    if word.starts_with("-e") {
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD.decode(args.get(at + 1)?.trim()).ok()?;
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16(&units).ok();
    }
    let from = at + usize::from(word.starts_with('-'));
    Some(args.get(from..)?.join(" ")).filter(|t| !t.trim().is_empty())
}

fn is_shell_script(path: &Path) -> bool {
    path.extension().is_some_and(|e| ["bat", "cmd", "ps1", "sh"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn script_text(path: &Path) -> Option<String> {
    let small = std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() < 256_000);
    std::fs::read(path).ok().filter(|_| small).and_then(|b| crate::tools::text_file::decode(&b).ok()).map(|(t, _)| t)
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;
