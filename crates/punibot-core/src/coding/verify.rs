//! The verify gate: after the agent edited code and is about to say it is
//! done, run the project's quick check (`cargo check`, `tsc --noEmit`,
//! `go build` …), then the tests that belong to the edited files, and hand
//! failures back for a fix round. Errors that have nothing to do with the
//! edits are said once and not held against them.
//!
//! [`gate`] is the whole procedure; the turn lends it a [`GateHost`] to run
//! commands and to show what happens.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

use super::check_output as output;
use super::project::{self, ProjectKind};
use super::related_tests;
use crate::config::{CodingToolsConfig, Config};
use crate::rules::proof::COARSE;
use crate::state::AppState;
use async_trait::async_trait;

pub use super::check_commands::is_check_command;
pub use super::check_output::{clip_output, shape_output, toolchain_missing};

/// Seconds the tests of the edited files may take, all commands together.
pub const TEST_SECONDS: u64 = 180;
/// [`ProjectKind::lang`] of the user's own check command, and of commands the
/// owner's rules want.
const CUSTOM: &str = "custom";
/// Runs out of time in a row after which a project's tests are left alone
/// until PUNI starts again (the first one may only have been a cold build).
const MAX_SLOW: u32 = 2;

/// One command to run: a build system and the edited files it covers.
#[derive(Debug, Clone)]
pub struct PendingCheck {
    pub kind: ProjectKind,
    pub command: String,
    pub files: Vec<PathBuf>,
    /// The tests of these files; the quick check has passed.
    pub tests: bool,
}

#[derive(Debug)]
struct Edit {
    path: PathBuf,
    seq: u64,
    /// What the edits took out of it: errors elsewhere may be about that.
    removed: HashSet<String>,
}

/// Something that needs no check for edits before `seq`.
#[derive(Debug)]
struct Settled {
    root: PathBuf,
    /// Empty: every build system there.
    langs: Vec<&'static str>,
    packages: Vec<String>,
    /// The tests too.
    tests: bool,
    /// What the agent ran, or the user's own command; empty for the gate's own
    /// checks.
    command: String,
    seq: u64,
}

/// What the turn edited, and what was checked since.
#[derive(Debug, Default)]
pub struct EditLog {
    seq: u64,
    edits: Vec<Edit>,
    settled: Vec<Settled>,
    /// Fix rounds already granted in this turn.
    pub fix_rounds: u32,
    /// Check → its problems the last time it failed.
    failed: HashMap<String, Vec<u64>>,
    /// The model has heard about errors that are not its own.
    told: bool,
    /// Every check of this turn and how it went.
    report: Vec<(u64, String)>,
    /// When a check last passed; `None` after one that failed.
    passed: Option<u64>,
    /// When what happened here began and ended, to place a change that is only
    /// found afterwards.
    clock: Vec<(u64, SystemTime, SystemTime)>,
}

/// What the owner's rules want to run before work is done.
#[derive(Debug, Default, Clone)]
pub struct Wanted {
    pub commands: Vec<WantedCommand>,
    /// The tests of the changed files, whatever the settings say.
    pub tests: bool,
    /// The turn is over: each of them runs once, and what fails is only told.
    pub last: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WantedCommand {
    pub command: String,
    /// Where it runs.
    pub root: PathBuf,
    /// It runs tests.
    pub tests: bool,
}

/// How a command ended.
#[derive(Debug, Clone, Default)]
pub struct CheckRun {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
    /// For the owner: what it did to files his rules keep, and what became of them.
    pub notices: Vec<String>,
}

/// What the gate needs from the turn it runs in.
#[async_trait]
pub trait GateHost: Send + Sync {
    /// Runs a command in `root` for at most `secs` seconds; see [`run_check`].
    async fn run(&self, root: &Path, command: &str, secs: u64) -> CheckRun;
    /// Shows the step: "running", then "done" or "error".
    async fn step(&self, command: &str, status: &str);
    /// One line for the user.
    async fn notice(&self, text: &str);
    /// Whether the approval mode lets this command run without a question.
    fn may_run(&self, command: &str) -> bool;
    /// Whether the owner's rules let it run at all (`Cấm lệnh`, `Cấm sửa`).
    fn allowed(&self, _command: &str, _root: &Path) -> bool {
        true
    }
    /// A check failed when there was no round left to put it right: `output`
    /// tells the next turn what is open.
    async fn left(&self, _command: &str, _output: &str) {}
    /// The user pressed Stop, or has written and waits for an answer.
    fn stopped(&self) -> bool;
}

/// Problems in files nobody edited that were reported before, by project:
/// they are old news in the next turn.
static KNOWN: LazyLock<Mutex<HashMap<PathBuf, HashSet<u64>>>> = LazyLock::new(Default::default);
/// Projects whose tests ran out of time, and how often in a row.
static SLOW: LazyLock<Mutex<HashMap<PathBuf, u32>>> = LazyLock::new(Default::default);

fn say(en: String, vi: String) -> String {
    if crate::island::ui_vi() {
        vi
    } else {
        en
    }
}

/// The names a text defines, without those so common that they tell nothing.
fn defined(text: &str) -> HashSet<String> {
    const COMMON: &[&str] = &["main", "new", "run", "test", "tests", "get", "set", "init", "name", "value", "type", "data", "item", "index", "error", "result", "default", "self", "this", "from", "into", "with", "app", "setup", "handler", "start", "stop", "open", "close", "read", "write", "update", "render", "props", "State", "Props", "Error", "Result", "Default", "Display"];
    let mut out = HashSet::new();
    for line in text.lines() {
        let name = super::code_search::symbol_at(line).filter(|(kind, _)| *kind != "heading").map(|(_, n)| n).or_else(|| method(line));
        if let Some(n) = name.filter(|n| n.len() > 2 && !COMMON.contains(&n.as_str())) {
            out.insert(n);
        }
    }
    out
}

/// `public async Task<int> Load(int id)`, `render() {`: definitions without a
/// keyword. A call that stands alone (`load(x)`) is none.
fn method(line: &str) -> Option<String> {
    let t = line.trim();
    let (head, _) = t.split_once('(')?;
    if !(t.ends_with('{') || (t.ends_with(')') && head.split_whitespace().count() > 1)) || head.contains(['=', '.', '"', '\'', '/', '#']) {
        return None;
    }
    let name = head.rsplit(|c: char| !(c.is_alphanumeric() || c == '_')).next()?;
    let keyword = |w: &str| {
        matches!(w, "if" | "for" | "while" | "switch" | "catch" | "return" | "else" | "elif" | "match" | "await" | "yield" | "throw" | "raise" | "new" | "super" | "function" | "foreach" | "using" | "lock" | "assert" | "print" | "del" | "not" | "and" | "or" | "in" | "go" | "defer")
    };
    (!name.is_empty() && !keyword(name) && !keyword(head.split_whitespace().next()?)).then(|| name.to_string())
}

/// The name other files know a file by: its module.
fn module_name(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let name = if matches!(stem, "mod" | "index" | "__init__") { path.parent()?.file_name()?.to_str()? } else { stem };
    (name.len() > 2 && !matches!(name, "lib" | "main" | "src")).then(|| name.to_string())
}

impl EditLog {
    /// A file the agent changed, with the diff of the change (`file_edit`).
    pub fn record_edit(&mut self, path: &Path, diff: &str) {
        self.tick();
        let gone: String = diff.lines().filter_map(|l| l.strip_prefix('-')).flat_map(|l| [l, "\n"]).collect();
        let mut removed = defined(&gone);
        if let Some(i) = self.edits.iter().position(|e| e.path == path) {
            removed.extend(self.edits.remove(i).removed);
        }
        self.edits.push(Edit { path: path.to_path_buf(), seq: self.seq, removed });
    }

    fn tick(&mut self) {
        self.tick_since(SystemTime::now());
    }

    /// (What is written at the very moment a command begins it still reads.)
    fn tick_since(&mut self, began: SystemTime) {
        let now = SystemTime::now();
        self.seq += 1;
        self.clock.push((self.seq, (began + COARSE).min(now), now));
    }

    /// A file that was changed without a tool saying so (`sed -i`, a script, a
    /// helper's command), found when the work ends. It takes the place it had
    /// by its time: a check that ran after it has seen it. `since`: when the
    /// work began; a file that says it is older was put there as it is.
    pub fn found(&mut self, path: &Path, since: SystemTime) {
        self.place(path, since, false);
    }

    /// A file a helper has changed, or an earlier turn, told when that work is
    /// taken over: it takes its place by its time too. But a helper works beside
    /// the agent, so a check that ran at that time may not have seen the change;
    /// and nobody else tells of a file that is gone by now.
    pub fn handed_over(&mut self, path: &Path, since: SystemTime) {
        self.place(path, since, true);
    }

    fn place(&mut self, path: &Path, since: SystemTime, beside: bool) {
        let when = std::fs::metadata(path).and_then(|m| m.modified()).ok().map(|m| m + COARSE).filter(|m| *m >= since);
        let known = self.edits.iter().position(|e| crate::workspaces::path_is_within(&e.path, path) && crate::workspaces::path_is_within(path, &e.path));
        let before = when.map(|m| self.clock.iter().rev().find(|(_, began, ended)| *(if beside { began } else { ended }) <= m).map_or(0, |(s, ..)| *s));
        let seq = match before {
            // (Behind the last check: that one proves nothing any more.)
            Some(s) if !beside || s < self.seq || s == 0 => s,
            // Gone, or with a time that tells nothing: after everything.
            None if known.is_some() && !beside => return,
            _ => {
                self.tick();
                self.seq
            }
        };
        match known {
            Some(i) => self.edits[i].seq = self.edits[i].seq.max(seq),
            None => self.edits.push(Edit { path: path.to_path_buf(), seq, removed: HashSet::new() }),
        }
    }

    /// Edited files no check has looked at since.
    pub fn open_files(&self, cfg: &CodingToolsConfig, project: &Path) -> Vec<PathBuf> {
        self.pending(cfg, project).into_iter().flat_map(|c| c.files).collect()
    }

    pub fn has_edits(&self) -> bool {
        !self.edits.is_empty()
    }

    /// Every file that was edited.
    pub fn files(&self) -> Vec<PathBuf> {
        self.edits.iter().map(|e| e.path.clone()).collect()
    }

    /// A shell command of the agent that `began` then ended well in `cwd`. When it
    /// was a check, what it covers needs no other one. Returns whether it was.
    pub fn note_command(&mut self, cwd: &Path, cmd: &str, began: SystemTime) -> bool {
        let was = self.settle_by(cwd, cmd, began);
        if was {
            self.passed = Some(self.seq);
            self.log(format!("`{}` (run by the agent): passed", cmd.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect::<String>()));
        }
        was
    }

    /// What this command covers, when it is a check, needs no other one.
    fn settle_by(&mut self, cwd: &Path, cmd: &str, began: SystemTime) -> bool {
        let checks = super::check_commands::checks_in(cmd);
        let was = !checks.is_empty();
        let command = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
        for c in checks {
            // `cd a\..\b`
            let mut root = PathBuf::new();
            for part in cwd.join(&c.dir).components() {
                match part {
                    Component::ParentDir => {
                        root.pop();
                    }
                    Component::CurDir => {}
                    p => root.push(p),
                }
            }
            self.tick_since(began);
            self.settled.push(Settled { root, langs: c.langs.to_vec(), packages: c.packages, tests: c.tests, command: command.clone(), seq: self.seq });
        }
        was
    }

    /// A check a rule wants has passed, run by the agent itself.
    pub fn note_wanted(&mut self, command: &str) {
        let line = format!("`{command}` (run by the agent, wanted by a rule): passed");
        self.tick();
        self.passed = Some(self.seq);
        if !self.report.last().is_some_and(|(_, l)| *l == line) {
            self.log(line);
        }
    }

    /// The owner's commands that have not run since the last change.
    fn wanted(&self, w: &Wanted) -> Vec<PendingCheck> {
        let newest = self.edits.iter().map(|e| e.seq).max().unwrap_or(0);
        let same = |a: &Path, b: &Path| plain(a) == plain(b);
        w.commands
            .iter()
            .filter(|c| !self.settled.iter().any(|s| s.seq > newest && s.langs.contains(&CUSTOM) && s.command == c.command && same(&s.root, &c.root)))
            .map(|c| PendingCheck { kind: custom(&c.command, c.root.clone()), command: c.command.clone(), files: self.files(), tests: c.tests })
            .collect()
    }

    /// Whether the tests of some edited file can be told ([`related_tests`]).
    pub fn has_related_tests(&self) -> bool {
        self.edits.iter().any(|e| project::kind_for_file(&e.path).is_some_and(|k| !related_tests::commands(&k, std::slice::from_ref(&e.path)).is_empty()))
    }

    /// The gate is done with a build system until something in it is edited again.
    fn settle(&mut self, kind: &ProjectKind, tests: bool) {
        self.tick();
        let command = if kind.lang == CUSTOM { kind.check.clone().unwrap_or_default() } else { String::new() };
        self.settled.push(Settled { root: kind.root.clone(), langs: vec![kind.lang], packages: Vec::new(), tests, command, seq: self.seq });
    }

    fn log(&mut self, line: String) {
        self.report.push((self.seq, line));
    }

    /// Every check of this turn and how it went, oldest first (evidence for
    /// [`crate::goals::judge`]).
    pub fn report(&self) -> String {
        let last_edit = self.edits.iter().map(|e| e.seq).max().unwrap_or(0);
        let from = self.report.len().saturating_sub(20);
        self.report[from..].iter().map(|(seq, l)| if *seq < last_edit { format!("{l} (files were edited after it)") } else { l.clone() }).collect::<Vec<_>>().join("\n")
    }

    /// A check or test run has passed since the last edit, and none has failed
    /// after it.
    pub fn proven(&self) -> bool {
        let last_edit = self.edits.iter().map(|e| e.seq).max().unwrap_or(0);
        self.passed.is_some_and(|at| at >= last_edit)
    }

    /// Whether the question "is everything done?" is worth a model call over
    /// the whole conversation: when nothing has shown that the work holds, or
    /// when `request` asks for several things and several files were changed,
    /// so that one may be forgotten. (Not when the agent has kept a list of them
    /// and all are done, `listed`.)
    pub fn needs_second_look(&self, request: &str, listed: bool) -> bool {
        !self.proven() || (!listed && self.edits.len() >= 3 && super::claims::has_parts(request))
    }

    fn covered(&self, kind: &ProjectKind, edit: u64, tests: bool) -> bool {
        self.settled.iter().any(|s| {
            s.seq > edit
                && (s.tests || !tests)
                && (s.langs.is_empty() || if kind.lang == CUSTOM { kind.check.as_deref().is_some_and(|c| s.command.contains(c)) } else { s.langs.contains(&kind.lang) })
                && (crate::workspaces::path_is_within(&s.root, &kind.root) || crate::workspaces::path_is_within(&kind.root, &s.root))
                && (s.packages.is_empty() || related_tests::cargo_package(&kind.root).is_some_and(|p| s.packages.contains(&p)))
        })
    }

    /// Checks needed now: for every build system with edits nobody checked its
    /// quick check, and once that is settled the tests of those files. A
    /// `verifyCommand` takes the place of both.
    pub fn pending(&self, cfg: &CodingToolsConfig, project: &Path) -> Vec<PendingCheck> {
        let custom = cfg.verify_command.trim();
        if !custom.is_empty() {
            let kind = self::custom(custom, project::git_root(project).unwrap_or_else(|| project.to_path_buf()));
            let newest = self.edits.iter().map(|e| e.seq).max();
            return match newest {
                Some(n) if !self.covered(&kind, n, false) => vec![PendingCheck { kind, command: custom.to_string(), files: self.edits.iter().map(|e| e.path.clone()).collect(), tests: false }],
                _ => Vec::new(),
            };
        }
        // Build system → files without a check, files without their tests.
        let mut groups: Vec<(ProjectKind, Vec<PathBuf>, Vec<PathBuf>)> = Vec::new();
        for e in &self.edits {
            let Some(kind) = project::kind_for_file(&e.path) else { continue };
            // (With the check switched off only a rule asks, and only for tests.)
            let check = cfg.verify && kind.check.is_some() && !self.covered(&kind, e.seq, false);
            let tests = !self.covered(&kind, e.seq, true);
            let at = groups.iter().position(|g| g.0.root == kind.root && g.0.lang == kind.lang).unwrap_or_else(|| {
                groups.push((kind, Vec::new(), Vec::new()));
                groups.len() - 1
            });
            if check {
                groups[at].1.push(e.path.clone());
            }
            if tests {
                groups[at].2.push(e.path.clone());
            }
        }
        let mut out = Vec::new();
        for (kind, check, tests) in groups {
            if !check.is_empty() {
                let mut command = kind.check.clone().unwrap_or_default();
                if command.contains("{files}") {
                    let list: Vec<String> = check.iter().filter(|f| f.is_file()).map(|f| project::quoted(&crate::workspaces::clean_win_path(f))).collect();
                    if list.is_empty() {
                        continue;
                    }
                    command = command.replace("{files}", &list.join(" "));
                }
                out.push(PendingCheck { kind, command, files: check, tests: false });
            } else if cfg.verify_tests == "related" {
                out.extend(related_tests::commands(&kind, &tests).into_iter().map(|command| PendingCheck { kind: kind.clone(), command, files: tests.clone(), tests: true }));
            }
        }
        out
    }

    /// Whether a problem is about the edits: it is in an edited file, or about
    /// something such a file defines or defined. Without a place nobody knows,
    /// so it counts; one that was there before the turn does not.
    fn concerns(&self, problem: &str, names: &HashSet<String>, root: &Path) -> bool {
        if self.in_edited_file(problem) {
            return true;
        }
        if KNOWN.lock().unwrap().get(&plain(root)).is_some_and(|k| k.contains(&output::fingerprint(problem))) {
            return false;
        }
        if !output::has_place(problem) {
            return true;
        }
        let words = |t: &str| t.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| names.contains(w));
        words(problem) || words(&output::code_at(problem, root))
    }

    fn in_edited_file(&self, problem: &str) -> bool {
        self.edits.iter().any(|e| output::names_file(problem, &e.path))
    }

    /// Names that edited files define, or did before.
    fn names(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        for e in &self.edits {
            out.extend(e.removed.iter().cloned());
            out.extend(module_name(&e.path));
            if std::fs::metadata(&e.path).is_ok_and(|m| m.is_file() && m.len() < 2_000_000) {
                out.extend(defined(&std::fs::read(&e.path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()));
            }
        }
        out
    }

    fn edited_list(&self, root: &Path) -> String {
        let base = project::git_root(root).unwrap_or_else(|| root.to_path_buf());
        let base = crate::workspaces::clean_win_path(&base);
        let mut names: Vec<String> = self.edits.iter().rev().take(12).map(|e| {
            let p = crate::workspaces::clean_win_path(&e.path);
            Path::new(&p).strip_prefix(&base).map(|r| r.to_string_lossy().into_owned()).unwrap_or(p).replace('\\', "/")
        }).collect();
        names.reverse();
        let more = self.edits.len().saturating_sub(names.len());
        format!("{}{}", names.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() })
    }

    /// What a finished check means: a message for the model, a line for the
    /// user, and whether it has to run again only after new edits.
    fn judge(&mut self, check: &PendingCheck, run: &CheckRun, secs: u64, max_rounds: u32) -> Verdict {
        let cmd = &check.command;
        let root = &check.kind.root;
        if check.tests && !run.timed_out {
            SLOW.lock().unwrap().remove(&plain(root));
        }
        // Python's compileall is content with a file it did not find.
        let unseen = run.code == Some(0) && cmd.contains("-m compileall") && run.output.lines().any(|l| l.starts_with("Can't list "));
        // pytest says 5 when there was nothing to run.
        if (run.code == Some(0) && !unseen) || (check.tests && cmd.contains("-m pytest") && run.code == Some(5)) {
            self.log(format!("`{cmd}`: passed"));
            self.passed = Some(self.seq);
            self.failed.remove(&check.key());
            return Verdict { passed: true, ..Default::default() };
        }
        if run.timed_out {
            // That says nothing about the code.
            self.log(format!("`{cmd}`: not finished after {secs} s"));
            let notice = if check.tests {
                let mut slow = SLOW.lock().unwrap();
                let n = slow.entry(plain(root)).or_insert(0);
                *n += 1;
                if *n >= MAX_SLOW {
                    say(
                        format!("The tests `{cmd}` did not finish in time again; they are left out until PUNI restarts (Settings → Coding turns them off)"),
                        format!("Test `{cmd}` lại không xong kịp nên sẽ được bỏ qua tới khi mở lại PUNI (tắt hẳn ở Cài đặt → Lập trình)"),
                    )
                } else {
                    say(format!("The tests `{cmd}` did not finish in {secs} s; skipped"), format!("Test `{cmd}` chưa xong sau {secs} giây nên được bỏ qua"))
                }
            } else {
                say(
                    format!("The check `{cmd}` did not finish in {secs} s; skipped (Settings → Coding has the limit)"),
                    format!("Kiểm tra `{cmd}` chưa xong sau {secs} giây nên được bỏ qua (đổi giới hạn ở Cài đặt → Lập trình)"),
                )
            };
            return Verdict { notice, ..Default::default() };
        }
        let lacks = if check.tests { related_tests::missing_package(root, &run.output) } else { None };
        if unseen || lacks.is_some() || matches!(run.code, Some(127 | 9009)) || toolchain_missing(&run.output) {
            self.log(format!("`{cmd}`: could not run here"));
            let why = match lacks {
                _ if unseen => say("it did not find a file it was to look at".into(), "không tìm thấy file cần kiểm tra".into()),
                Some(p) => say(format!("the Python that ran it has no `{p}`"), format!("Python trên máy chưa có gói `{p}`")),
                None => say("a tool it needs is missing or busy".into(), "thiếu công cụ cần thiết hoặc công cụ đang bận".into()),
            };
            return Verdict { notice: say(format!("Skipped `{cmd}`: {why}"), format!("Bỏ qua `{cmd}`: {why}")), ..Default::default() };
        }

        let all = output::problems(&run.output);
        let mut prints: Vec<u64> = all.iter().map(|p| output::fingerprint(p)).collect();
        if all.is_empty() {
            prints.push(output::fingerprint(&shape_output(&run.output)));
        }
        prints.sort_unstable();
        self.log(format!("`{cmd}`: failed, {} problem(s)", all.len().max(1)));
        self.passed = None;
        let names = self.names();
        if !check.tests && !all.is_empty() && !all.iter().any(|p| self.concerns(p, &names, root)) {
            let old = KNOWN.lock().unwrap().insert(plain(root), prints.iter().copied().collect()).is_some_and(|k| prints.iter().all(|p| k.contains(p)));
            let notice = say(format!("The check `{cmd}` fails because of errors in files that were not edited"), format!("Kiểm tra `{cmd}` báo lỗi ở những file không được sửa lần này"));
            let prompt = (!old && !std::mem::replace(&mut self.told, true)).then(|| self.elsewhere_prompt(check, &all));
            return Verdict { failed: true, notice, prompt, own: false, ..Default::default() };
        }
        let same = self.failed.insert(check.key(), prints.clone()) == Some(prints);
        if same || self.fix_rounds >= max_rounds {
            // What is left outside the edited files is old news from now on.
            if !check.tests {
                KNOWN.lock().unwrap().insert(plain(root), all.iter().filter(|p| !self.in_edited_file(p)).map(|p| output::fingerprint(p)).collect());
            }
            let notice = if same {
                say(format!("`{cmd}` still fails with the same errors"), format!("`{cmd}` vẫn báo đúng những lỗi đó sau khi sửa"))
            } else {
                say(format!("`{cmd}` still fails after {max_rounds} fix round(s); stopping here"), format!("`{cmd}` vẫn lỗi sau {max_rounds} lượt sửa nên dừng ở đây"))
            };
            return Verdict { failed: true, notice, ..Default::default() };
        }
        Verdict {
            failed: true,
            notice: say(format!("`{cmd}` failed; asking for a fix"), format!("`{cmd}` báo lỗi, đang yêu cầu sửa")),
            prompt: Some(self.failure_prompt(check, &run.output, self.fix_rounds + 1, max_rounds)),
            own: true,
            ..Default::default()
        }
    }

    /// The message that sends a failed check back to the model: the problems
    /// in edited files whole, the others by name.
    pub fn failure_prompt(&self, check: &PendingCheck, out: &str, round: u32, max_rounds: u32) -> String {
        let (cmd, root) = (&check.command, crate::workspaces::clean_win_path(&check.kind.root));
        let all = output::problems(out);
        let edited = self.edited_list(&check.kind.root);
        if check.tests {
            return format!(
                "The tests that belong to the files you edited ({edited}) fail: `{cmd}` (in `{root}`). Fix the cause before you finish. \
                 Do not weaken, skip or delete a test to make it pass; when the behaviour was meant to change, correct the test and say so. \
                 If one fails for a reason that was there before your change, leave it and say that. Fix round {round} of {max_rounds}.\n\n```\n{}\n```",
                shape_output(out).trim()
            );
        }
        let names = self.names();
        let (mut own, mut others): (Vec<&str>, Vec<&str>) = all.iter().map(String::as_str).partition(|p| self.in_edited_file(p) || !output::has_place(p));
        // Nothing in the edited files, but about what they define.
        if own.is_empty() {
            (own, others) = others.into_iter().partition(|p| self.concerns(p, &names, &check.kind.root));
        }
        let shown = if own.is_empty() { shape_output(out) } else { output::fit(&own, if others.is_empty() { output::MAX_SHAPED } else { output::MAX_SHAPED * 4 / 5 }) };
        let rest = if others.is_empty() {
            String::new()
        } else {
            format!("\n\nErrors in files you did not edit. Fix them only if your change caused them; leave older ones alone:\n{}", headlines(&others, output::MAX_SHAPED / 5))
        };
        format!(
            "After your edits the project check `{cmd}` (in `{root}`) fails. Fix what your change broke before you finish; do not just describe it. Fix round {round} of {max_rounds}.\n\
             You edited: {edited}\n\n```\n{}\n```{rest}",
            shown.trim()
        )
    }

    /// The one message about errors that are not the agent's.
    fn elsewhere_prompt(&self, check: &PendingCheck, all: &[String]) -> String {
        format!(
            "The project check `{}` (in `{}`) fails, but no error is in a file you edited ({}) or about anything defined there. They were most likely there before:\n{}\n\
             If your change did cause one of them, fix it. If not, leave them alone and tell the user in one sentence that the check fails for these older reasons. You will not be asked about them again.",
            check.command,
            crate::workspaces::clean_win_path(&check.kind.root),
            self.edited_list(&check.kind.root),
            headlines(&all.iter().map(String::as_str).collect::<Vec<_>>(), 1_500),
        )
    }
}

/// A command that is no build system's: it runs as it is written.
fn custom(command: &str, root: PathBuf) -> ProjectKind {
    ProjectKind { lang: CUSTOM, label: "Custom check", root, check: Some(command.to_string()), exts: &[] }
}

/// A project as a key: the same folder is written with and without `\\?\`.
fn plain(root: &Path) -> PathBuf {
    PathBuf::from(crate::workspaces::clean_win_path(root))
}

fn headlines(problems: &[&str], max: usize) -> String {
    let mut out = String::new();
    for (i, p) in problems.iter().enumerate() {
        let line = format!("- {}\n", output::headline(p));
        if out.chars().count() + line.chars().count() > max || i == 10 {
            out.push_str(&format!("- and {} more", problems.len() - i));
            break;
        }
        out.push_str(&line);
    }
    out.trim_end().to_string()
}

impl PendingCheck {
    /// A script the project names itself (`npm run typecheck`): it does whatever
    /// is written there, so the approval mode decides on it as it does when the
    /// model calls it. Not a build tool PUNI starts itself, nor the user's own
    /// command.
    fn is_script(&self) -> bool {
        const TOOLS: &[&str] = &["cargo check ", "npx --no-install tsc ", "deno check ", "go build ", "python -m compileall ", "dotnet build "];
        !self.tests && self.kind.lang != CUSTOM && !TOOLS.iter().any(|t| self.command.starts_with(t))
    }

    fn key(&self) -> String {
        let command = if self.kind.lang == CUSTOM { self.command.as_str() } else { "" };
        format!("{}|{}|{}|{command}", self.kind.root.display(), self.kind.lang, self.tests)
    }
}

#[derive(Debug, Default)]
struct Verdict {
    passed: bool,
    failed: bool,
    /// For the user; empty: nothing.
    notice: String,
    /// For the model: the turn goes on.
    prompt: Option<String>,
    /// The prompt is about the agent's own errors and costs a fix round.
    own: bool,
}

/// Runs what the edits of the turn still need. Returns a message for the model
/// when something failed that it should look at; `None` when the turn may end.
pub async fn gate(edits: &mut EditLog, cfg: &CodingToolsConfig, project: &Path, host: &dyn GateHost) -> Option<String> {
    gate_for(edits, &Wanted::default(), cfg, project, host).await
}

/// What failed and goes back to the model.
#[derive(Default)]
struct Back {
    prompts: Vec<String>,
    /// Some of it is the agent's own doing: it costs a fix round.
    own: bool,
    keys: HashSet<String>,
}

impl Back {
    /// Said also when the checks behind it were put off: later the same errors
    /// would count as left although they were asked about.
    fn message(self, edits: &mut EditLog) -> Option<String> {
        if self.prompts.is_empty() {
            return None;
        }
        edits.fix_rounds += u32::from(self.own);
        Some(self.prompts.join("\n\n---\n\n"))
    }
}

/// [`gate`] with what the owner's rules want: their commands run first, and
/// what they have checked (`cargo clippy`, `pnpm test`) the app does not check
/// again. Its own check and the tests of the edited files run beside them.
pub async fn gate_for(edits: &mut EditLog, wanted: &Wanted, cfg: &CodingToolsConfig, project: &Path, host: &dyn GateHost) -> Option<String> {
    let mut until: Option<Instant> = None;
    let mut back = Back::default();
    let first = allowed(edits.wanted(wanted), host).await;
    if !run_all(edits, &first, wanted, cfg, host, &mut until, &mut back).await {
        return back.message(edits);
    }
    let mut asked: Vec<CodingToolsConfig> = Vec::new();
    if cfg.verify && !wanted.last {
        asked.push(CodingToolsConfig { verify_tests: if wanted.tests { "related".into() } else { cfg.verify_tests.clone() }, ..cfg.clone() });
    }
    // The tests alone, where the app's own check does not bring them along.
    if wanted.tests && (wanted.last || !cfg.verify || !cfg.verify_command.trim().is_empty()) {
        asked.push(CodingToolsConfig { verify: false, verify_command: String::new(), verify_tests: "related".into(), ..cfg.clone() });
    }
    let mut told = false;
    for cfg in asked {
        // The check, then the tests; more rounds than that are not possible.
        for _ in 0..4 {
            let checks = allowed(edits.pending(&cfg, project), host).await;
            let slow = |c: &PendingCheck| SLOW.lock().unwrap().get(&plain(&c.kind.root)).is_some_and(|n| *n >= MAX_SLOW);
            if wanted.tests && !told && checks.iter().any(|c| c.tests && slow(c)) {
                told = true;
                host.notice(&say("A rule wants the tests to run, but they did not finish in time twice; they were left out".into(), "Quy tắc muốn chạy test, nhưng test đã hai lần không xong kịp nên được bỏ qua".into())).await;
            }
            // A script that needs a question is left out, as tests are. It counts as
            // done with: the tests behind it would wait for it.
            let (scripts, mut checks): (Vec<PendingCheck>, Vec<PendingCheck>) = checks.into_iter().partition(|c| c.is_script() && !host.may_run(&c.command));
            scripts.iter().for_each(|c| edits.settle(&c.kind, false));
            checks.retain(|c| !c.tests || (wanted.tests || host.may_run(&c.command)) && !slow(c));
            if checks.is_empty() && scripts.is_empty() {
                break;
            }
            let before = back.prompts.len();
            if !run_all(edits, &checks, wanted, &cfg, host, &mut until, &mut back).await {
                return back.message(edits);
            }
            if back.prompts.len() > before {
                break;
            }
        }
    }
    back.message(edits)
}

/// What the owner's rules forbid never runs, a check neither.
async fn allowed(checks: Vec<PendingCheck>, host: &dyn GateHost) -> Vec<PendingCheck> {
    let (allowed, forbidden): (Vec<PendingCheck>, Vec<PendingCheck>) = checks.into_iter().partition(|c| host.allowed(&c.command, &c.kind.root));
    for c in &forbidden {
        host.notice(&say(format!("Not run, the owner's rules forbid it: {}", c.command), format!("Không chạy vì quy tắc của chủ máy cấm: {}", c.command))).await;
    }
    allowed
}

/// Runs checks one after the other. False when the user pressed Stop or has
/// written meanwhile: those that had ended by then count all the same.
async fn run_all(edits: &mut EditLog, checks: &[PendingCheck], wanted: &Wanted, cfg: &CodingToolsConfig, host: &dyn GateHost, until: &mut Option<Instant>, back: &mut Back) -> bool {
    let mut settled: Vec<(&PendingCheck, bool)> = Vec::new();
    let mut whole = true;
    for check in checks {
        let secs = if check.tests {
            until.get_or_insert_with(|| Instant::now() + Duration::from_secs(TEST_SECONDS)).saturating_duration_since(Instant::now()).as_secs().max(5)
        } else {
            cfg.verify_timeout.max(10) as u64
        };
        host.step(&check.command, "running").await;
        let run = host.run(&check.kind.root, &check.command, secs).await;
        // (Also of a check that passes: nobody else tells him.)
        for n in &run.notices {
            host.notice(n).await;
        }
        if host.stopped() {
            host.step(&check.command, "error").await;
            whole = false;
            break;
        }
        // At the end of a turn nothing is sent back any more.
        let v = edits.judge(check, &run, secs, if wanted.last { 0 } else { cfg.verify_fix_rounds });
        host.step(&check.command, if v.failed { "error" } else { "done" }).await;
        let notice = match (wanted.last, v.passed, v.failed) {
            (true, true, _) => say(format!("Checked before the end, as a rule wants: `{}` passed", check.command), format!("Đã kiểm tra trước khi dừng theo quy tắc: `{}` đạt", check.command)),
            (true, _, true) => say(format!("`{}`, which a rule wants before work is done, fails; the work is not finished", check.command), format!("`{}` mà quy tắc yêu cầu trước khi xong đang báo lỗi; việc này chưa xong", check.command)),
            _ => v.notice,
        };
        if !notice.is_empty() {
            host.notice(&notice).await;
        }
        if wanted.last && v.failed {
            host.left(&check.command, &shape_output(&run.output)).await;
        } else if let Some(p) = v.prompt.filter(|_| !wanted.last) {
            back.prompts.push(p);
            back.own |= v.own;
            if v.own {
                back.keys.insert(check.key());
            }
        }
        settled.push((check, v.passed));
    }
    for (check, passed) in settled {
        // What goes back for a fix is open until the next edit or check.
        if back.keys.contains(&check.key()) {
            continue;
        }
        // Tests of a project that does not compile would only say so again.
        let no_tests = check.tests || (!passed && matches!(check.kind.lang, "rust" | "go" | "dotnet"));
        edits.settle(&check.kind, no_tests);
        if passed && check.kind.lang == CUSTOM {
            edits.settle_by(&check.kind.root, &check.command, SystemTime::now());
        }
    }
    whole
}

/// Runs a check for [`GateHost::run`]. Stop ends it at once, and everything it
/// started.
pub async fn run_check(state: &AppState, cfg: &Config, root: &Path, command: &str, secs: u64, cancel: &watch::Receiver<bool>) -> CheckRun {
    use crate::exec_sessions::{ExecSpec, Wait};
    let failed = |output: String| CheckRun { output, ..Default::default() };
    let picked = match crate::tools::shell_pick::pick(command, None) {
        Ok(p) => p,
        Err(e) => return failed(e),
    };
    let spec = ExecSpec {
        command: picked.command,
        shell: picked.kind,
        cwd: PathBuf::from(crate::workspaces::clean_win_path(root)),
        env: crate::tools::shell::build_env(&cfg.tools.exec),
        max_runtime: Some(Duration::from_secs(secs)),
        idle_timeout: 0,
        idle_terminate: false,
        keep_stdin: false,
        owner: String::new(),
        net: crate::rules::net::for_check(cfg, root, command).await,
    };
    let sessions = &state.exec_sessions;
    let id = match sessions.start(spec).await {
        Ok(id) => id,
        Err(e) => return failed(e),
    };
    let mut cancel = cancel.clone();
    let stop = async {
        // When nobody can stop the turn any more, only the time limit counts.
        if cancel.wait_for(|c| *c).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let done = tokio::select! {
        r = sessions.interact(&id, None, false, Wait::UntilExit((secs + 10) * 1000)) => r,
        _ = stop => sessions.terminate(&id).await,
    };
    match done {
        Ok(p) => CheckRun {
            code: p.exit_code,
            timed_out: p.reason == "max_runtime" || !p.done,
            output: [clip_output(&p.output, 200_000)].into_iter().chain(p.told.lines).collect::<Vec<_>>().join("\n\n"),
            notices: p.told.notices,
        },
        Err(e) => failed(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Answer = Box<dyn Fn(&str) -> CheckRun + Send>;

    /// A project folder and a host that answers instead of running anything.
    struct Bench {
        root: PathBuf,
        /// Asked with each command.
        answer: Mutex<Answer>,
        ran: Mutex<Vec<String>>,
        steps: Mutex<Vec<String>>,
        notices: Mutex<Vec<String>>,
        may: AtomicBool,
        stop: std::sync::Arc<AtomicBool>,
    }

    #[async_trait]
    impl GateHost for Bench {
        async fn run(&self, _root: &Path, command: &str, _secs: u64) -> CheckRun {
            self.ran.lock().unwrap().push(command.to_string());
            (self.answer.lock().unwrap())(command)
        }
        async fn step(&self, _command: &str, status: &str) {
            self.steps.lock().unwrap().push(status.to_string());
        }
        async fn notice(&self, text: &str) {
            self.notices.lock().unwrap().push(text.to_string());
        }
        fn may_run(&self, _command: &str) -> bool {
            self.may.load(Ordering::SeqCst)
        }
        fn stopped(&self) -> bool {
            self.stop.load(Ordering::SeqCst)
        }
    }

    impl Bench {
        fn new(files: &[(&str, &str)], answer: impl Fn(&str) -> CheckRun + Send + 'static) -> Self {
            let root = std::env::temp_dir().join(format!("punibot-verify-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(root.join(".git")).unwrap();
            let b = Bench { root, answer: Mutex::new(Box::new(answer)), ran: Default::default(), steps: Default::default(), notices: Default::default(), may: AtomicBool::new(true), stop: Default::default() };
            for (f, t) in files {
                b.put(f, t);
            }
            b
        }
        fn put(&self, f: &str, t: &str) {
            let p = self.root.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, t).unwrap();
        }
        fn answers(&self, answer: impl Fn(&str) -> CheckRun + Send + 'static) {
            *self.answer.lock().unwrap() = Box::new(answer);
        }
        fn edit(&self, log: &mut EditLog, f: &str) {
            log.record_edit(&self.root.join(f), "");
        }
        async fn gate(&self, log: &mut EditLog) -> Option<String> {
            gate(log, &CodingToolsConfig::default(), &self.root, self).await
        }
        fn ran(&self) -> Vec<String> {
            std::mem::take(&mut self.ran.lock().unwrap())
        }
        fn notices(&self) -> Vec<String> {
            std::mem::take(&mut self.notices.lock().unwrap())
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn passed() -> CheckRun {
        CheckRun { code: Some(0), ..Default::default() }
    }

    fn fails(output: &str) -> CheckRun {
        CheckRun { code: Some(101), output: output.into(), ..Default::default() }
    }

    const CRATE: &[(&str, &str)] = &[
        ("Cargo.toml", "[package]\nname = \"demo\"\n"),
        ("src/lib.rs", "mod a;\nmod b;\nmod z;\n"),
        ("src/a.rs", "pub fn combine(x: i32) -> i32 { x }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n"),
        ("src/b.rs", "pub fn twice() {}\n"),
        ("src/z.rs", ""),
    ];
    const CHECK: &str = "cargo check --all-targets --quiet";
    const TESTS: &str = "cargo test -q -p demo --lib -- a::";

    #[tokio::test]
    async fn the_check_runs_then_the_tests_then_nothing() {
        let b = Bench::new(CRATE, |_| passed());
        let mut log = EditLog::default();
        assert_eq!(b.gate(&mut log).await, None);
        assert!(b.ran().is_empty() && !log.has_edits());
        b.edit(&mut log, "src/a.rs");
        b.edit(&mut log, "README.md");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran(), [CHECK, TESTS]);
        assert_eq!(*b.steps.lock().unwrap(), ["running", "done", "running", "done"]);
        assert_eq!(b.gate(&mut log).await, None);
        assert!(b.ran().is_empty(), "nothing was edited since");
        b.edit(&mut log, "src/b.rs");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran(), [CHECK], "that file has no tests, and the others are done");
        assert!(b.notices().is_empty());
        let report = log.report();
        assert!(report.contains(&format!("`{TESTS}`: passed (files were edited after it)")) && report.ends_with(&format!("`{CHECK}`: passed")), "{report}");
        // The tests are left out when they would need a question, or by choice.
        b.may.store(false, Ordering::SeqCst);
        b.edit(&mut log, "src/a.rs");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran(), [CHECK]);
        b.may.store(true, Ordering::SeqCst);
        b.edit(&mut log, "src/a.rs");
        let cfg = CodingToolsConfig { verify_tests: "off".into(), ..Default::default() };
        assert_eq!(gate(&mut log, &cfg, &b.root, &b).await, None);
        assert_eq!(b.ran(), [CHECK]);
    }

    /// `npm run typecheck` runs whatever the project has written there: where the
    /// model would be asked about it, the gate does not start it either.
    #[tokio::test]
    async fn a_script_of_the_project_goes_by_the_approval_mode() {
        const SCRIPT: &str = "npm run typecheck";
        assert!(!crate::coding::approval::is_read_only_command(SCRIPT, None), "the modes that ask do so about it");
        let b = Bench::new(&[("package.json", r#"{"scripts":{"typecheck":"node tools/x.js"}}"#), ("src/a.ts", "export const a = 1;\n"), ("node_modules/vitest/package.json", "{}")], |_| passed());
        for runs in [true, false] {
            b.may.store(runs, Ordering::SeqCst);
            let mut log = EditLog::default();
            b.edit(&mut log, "src/a.ts");
            assert_eq!(b.gate(&mut log).await, None);
            let ran = b.ran();
            assert_eq!((ran.len(), ran.iter().any(|c| c == SCRIPT)), if runs { (2, true) } else { (0, false) }, "{ran:?}");
            assert_eq!(log.proven(), runs, "what did not run shows nothing");
        }
        assert!(b.notices().is_empty());
        // Tests a rule of the owner wants do not get lost with it.
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.ts");
        let wanted = Wanted { tests: true, ..Default::default() };
        assert_eq!(gate_for(&mut log, &wanted, &CodingToolsConfig::default(), &b.root, &b).await, None);
        let ran = b.ran();
        assert!(ran.len() == 1 && ran[0].contains("vitest related"), "{ran:?}");
        // His own check command is no script somebody else has written.
        let cfg = CodingToolsConfig { verify_command: SCRIPT.into(), ..Default::default() };
        b.edit(&mut log, "src/a.ts");
        assert_eq!(gate(&mut log, &cfg, &b.root, &b).await, None);
        assert_eq!(b.ran(), [SCRIPT]);
    }

    /// The build tools PUNI starts itself are no scripts, whatever is edited.
    #[test]
    fn build_tools_are_no_scripts() {
        for (file, script) in [("Cargo.toml", false), ("deno.json", false), ("go.mod", false), ("pyproject.toml", false), ("app.csproj", false), ("package.json", true)] {
            let b = Bench::new(&[(file, r#"{"scripts":{"type-check":"tsc"}}"#)], |_| passed());
            let kind = project::detect(&b.root).remove(0);
            let command = kind.check.clone().unwrap();
            assert_eq!(PendingCheck { kind, command: command.clone(), files: Vec::new(), tests: false }.is_script(), script, "{command}");
        }
        let b = Bench::new(&[("package.json", "{}"), ("tsconfig.json", "{}"), ("node_modules/typescript/package.json", "{}")], |_| passed());
        let kind = project::detect(&b.root).remove(0);
        let command = kind.check.clone().unwrap();
        assert!(command.contains("tsc") && !PendingCheck { kind, command, files: Vec::new(), tests: false }.is_script());
    }

    #[tokio::test]
    async fn what_a_check_did_to_closed_files_is_told() {
        let b = Bench::new(CRATE, |c| CheckRun { notices: if c == CHECK { vec!["docs/a.md was put back".to_string()] } else { Vec::new() }, ..passed() });
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.notices(), ["docs/a.md was put back"], "though it passed");
    }

    #[tokio::test]
    async fn what_the_agent_checked_itself_is_not_checked_again() {
        let b = Bench::new(CRATE, |_| passed());
        b.put("tool.py", "");
        b.put("pyproject.toml", "");
        let cfg = CodingToolsConfig::default();
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        b.edit(&mut log, "tool.py");
        assert_eq!(log.pending(&cfg, &b.root).len(), 2);
        assert!(log.pending(&cfg, &b.root)[1].command.contains("compileall -q '") && log.pending(&cfg, &b.root)[1].command.contains("tool.py'"));
        // Rust is checked by this, Python is not, and nothing by the second one.
        assert!(log.note_command(&b.root, "cargo test -p demo", SystemTime::now()) && !log.note_command(&b.root, "git status", SystemTime::now()));
        let p = log.pending(&cfg, &b.root);
        assert_eq!((p.len(), p[0].kind.lang), (1, "python"));
        assert!(log.note_command(&b.root.join("src"), "cd .. && make check", SystemTime::now()));
        assert!(log.pending(&cfg, &b.root).is_empty(), "make checks everything there");
        b.edit(&mut log, "src/a.rs");
        assert!(log.note_command(&b.root, "cargo check -p other", SystemTime::now()) && log.pending(&cfg, &b.root).len() == 1, "another crate");
        log.note_command(&b.root.join("elsewhere"), "cargo check", SystemTime::now());
        log.note_command(&b.root, "cargo check -p demo", SystemTime::now());
        let p = log.pending(&cfg, &b.root);
        assert_eq!(p.iter().map(|c| c.command.as_str()).collect::<Vec<_>>(), [TESTS], "a check is no test");
        assert!(log.report().contains("`cargo check -p demo` (run by the agent): passed"));
        // The user's own command, with or without the agent's help.
        let cfg = CodingToolsConfig { verify_command: "npm run ok".into(), ..Default::default() };
        let mut log = EditLog::default();
        b.edit(&mut log, "notes.txt");
        assert_eq!(log.pending(&cfg, &b.root)[0].command, "npm run ok");
        log.note_command(&b.root, "cargo check", SystemTime::now());
        assert_eq!(log.pending(&cfg, &b.root).len(), 1);
        log.note_command(&b.root, "npm run ok", SystemTime::now());
        assert_eq!(log.pending(&cfg, &b.root).len(), 1, "a script of unknown purpose is no check");
        log.note_command(&b.root, "npm run ok && npm test", SystemTime::now());
        assert!(log.pending(&cfg, &b.root).is_empty());
    }

    /// What a helper has changed takes its place by the time of the file: a check
    /// begun behind it counts. One in front of it does not, nor one that ran beside
    /// it, nor any when the time tells nothing.
    #[test]
    fn a_check_behind_a_helpers_change_counts() {
        let b = Bench::new(CRATE, |_| passed());
        let (cfg, file, now) = (CodingToolsConfig::default(), b.root.join("src/b.rs"), SystemTime::now());
        let ago = |s: u64| now - Duration::from_secs(s);
        let log_of = |known: bool, began: SystemTime| {
            let mut log = EditLog::default();
            if known {
                b.edit(&mut log, "src/b.rs");
            }
            log.note_command(&b.root, "cargo test", began);
            log
        };
        let stamped = |at: SystemTime| fs::File::options().write(true).open(&file).unwrap().set_modified(at).unwrap();
        for (written, since, began, counts) in [
            (ago(10), ago(60), ago(5), true),
            (ago(10), ago(60), ago(20), false),
            (now + Duration::from_secs(60), ago(60), ago(5), false),
            // Copied with the time it had elsewhere; and left by an earlier turn.
            (ago(3_600), ago(60), ago(5), false),
            (ago(3_600), SystemTime::UNIX_EPOCH, ago(5), true),
        ] {
            stamped(written);
            for known in [false, true] {
                let mut log = log_of(known, began);
                log.handed_over(&file, since);
                assert_eq!((log.pending(&cfg, &b.root).is_empty(), log.proven()), (counts, counts), "{written:?} {since:?} {began:?} {known}");
                log.note_command(&b.root, "cargo test", SystemTime::now());
                assert!(log.pending(&cfg, &b.root).is_empty() && log.proven(), "the next one has seen it");
            }
        }
        // What the line of the check has written itself (`cargo fmt && cargo test`).
        stamped(ago(10));
        let mut log = log_of(false, ago(20));
        log.found(&file, ago(60));
        assert!(log.has_edits() && log.pending(&cfg, &b.root).is_empty());
        // One that is gone may be what the others need.
        fs::remove_file(&file).unwrap();
        for known in [false, true] {
            let mut log = log_of(known, ago(5));
            log.handed_over(&file, ago(60));
            assert_eq!(log.pending(&cfg, &b.root).len(), 1);
        }
    }

    #[tokio::test]
    async fn own_errors_come_back_whole_and_others_by_name() {
        let out = "error[E0308]: mismatched types\n --> src\\a.rs:1:33\n  |\n1 | pub fn combine(x: i32) -> i32 { \"\" }\n  |                                 ^^ expected `i32`\n\nerror[E0425]: cannot find value `q` in this scope\n --> src\\z.rs:3:5\n  |\n3 |     q\n  |     ^ not found\n\nerror: could not compile `demo`\n";
        let b = Bench::new(CRATE, move |_| fails(out));
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        let p = b.gate(&mut log).await.unwrap();
        let (own, others) = p.split_once("Errors in files you did not edit").expect(&p);
        assert!(own.contains("Fix round 1 of 2") && own.contains("You edited: src/a.rs") && own.contains("expected `i32`") && !own.contains("z.rs"), "{p}");
        assert!(others.contains("only if your change caused them") && others.contains(r"- error[E0425]: cannot find value `q` in this scope (src\z.rs:3:5)") && !others.contains("not found"), "{p}");
        assert_eq!((b.ran().len(), log.fix_rounds), (1, 1), "no tests while it does not compile");
        // The same errors a few lines further down: the fix did not help.
        b.edit(&mut log, "src/a.rs");
        let moved = out.replace(":1:33", ":9:33").replace("1 |", "9 |");
        b.answers(move |_| fails(&moved));
        b.notices();
        assert_eq!(b.gate(&mut log).await, None);
        assert!(b.notices()[0].contains("cargo check"), "the user hears of it");
        assert_eq!(b.ran().len(), 1);
        assert!(log.report().contains("failed, 2 problem(s)"));
    }

    #[tokio::test]
    async fn fix_rounds_end() {
        let n = std::sync::atomic::AtomicU32::new(0);
        let b = Bench::new(CRATE, move |_| fails(&format!("error: problem {}\n --> src\\a.rs:1:1\n", "x".repeat(1 + n.fetch_add(1, Ordering::SeqCst) as usize))));
        let mut log = EditLog::default();
        for round in 1..=2 {
            b.edit(&mut log, "src/a.rs");
            assert!(b.gate(&mut log).await.unwrap().contains(&format!("Fix round {round} of 2")));
        }
        b.edit(&mut log, "src/a.rs");
        b.notices();
        assert_eq!(b.gate(&mut log).await, None);
        assert!(b.notices()[0].contains('2'));
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran().len(), 3, "and it is not run again for nothing");
    }

    #[tokio::test]
    async fn old_errors_elsewhere_are_said_once() {
        let out = "error[E0425]: cannot find value `q` in this scope\n --> src\\z.rs:3:5\n  |\n3 |     q\n  |     ^ not found\n";
        let b = Bench::new(CRATE, move |_| fails(out));
        let mut log = EditLog::default();
        b.edit(&mut log, "src/b.rs");
        let p = b.gate(&mut log).await.unwrap();
        assert!(p.contains("no error is in a file you edited (src/b.rs)") && p.contains("cannot find value `q`") && p.contains("leave them alone"), "{p}");
        assert_eq!(log.fix_rounds, 0, "it costs no fix round");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran(), [CHECK], "once is enough, and no tests in a crate that does not compile");
        b.edit(&mut log, "src/b.rs");
        assert_eq!(b.gate(&mut log).await, None);
        // The next turn does not start over with it, but a new error counts.
        let mut log = EditLog::default();
        b.edit(&mut log, "src/b.rs");
        b.notices();
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!((b.ran().len(), b.notices().len()), (2, 1));
        b.answers(move |_| fails(&format!("{out}\nerror: boom\n --> src\\b.rs:1:1\n")));
        b.edit(&mut log, "src/b.rs");
        let p = b.gate(&mut log).await.unwrap();
        assert!(p.contains("error: boom") && p.contains("Fix round 1 of 2"), "{p}");
    }

    #[tokio::test]
    async fn an_error_about_something_the_edit_defined_is_the_edits() {
        // TypeScript names neither the function nor its file.
        let b = Bench::new(
            &[("package.json", r#"{"scripts":{"typecheck":"tsc"}}"#), ("tsconfig.json", "{}"), ("src/math.ts", "export function addAll(a, b, c) {}\n"), ("src/page.ts", "let x;\nconst y = addAll(1, 2);\n"), ("src/other.ts", "a();\n")],
            |_| fails("src/page.ts(2,11): error TS2554: Expected 3 arguments, but got 2.\n"),
        );
        let mut log = EditLog::default();
        b.edit(&mut log, "src/math.ts");
        let p = b.gate(&mut log).await.unwrap();
        assert!(p.contains("Fix round 1 of 2") && p.contains("TS2554"), "{p}");
        // Renamed away: the old name is only in the diff.
        let mut log = EditLog::default();
        b.put("src/math.ts", "export function sum3(a, b, c) {}\n");
        log.record_edit(&b.root.join("src/math.ts"), "@@ -1,1 +1,1 @@\n-export function addAll(a, b, c) {}\n+export function sum3(a, b, c) {}");
        assert!(b.gate(&mut log).await.unwrap().contains("Fix round 1 of 2"));
        // Nothing to do with it.
        let mut log = EditLog::default();
        b.edit(&mut log, "src/other.ts");
        assert!(b.gate(&mut log).await.unwrap().contains("leave them alone"));
        assert_eq!(defined("pub fn alpha() {}\nclass Beta:\n    async def gamma(self):\n  public async Task<int> Delta(int x)\nload(x)\nif (ready) {\nconst eps = 1\nfunc (r *T) Zeta() {\n# heading\nfn new() {}"), ["alpha", "Beta", "gamma", "Delta", "eps", "Zeta"].map(String::from).into());
    }

    #[tokio::test]
    async fn failing_tests_go_back_too() {
        let b = Bench::new(CRATE, |c| if c == CHECK { passed() } else { fails("failures:\n\n---- a::tests::t stdout ----\n\nthread 'a::tests::t' (7) panicked at src\\a.rs:5:9:\nassertion `left == right` failed\n  left: 1\n right: 2\n\n\nfailures:\n    a::tests::t\n\ntest result: FAILED. 0 passed; 1 failed\n\nerror: test failed, to rerun pass `--lib`\n") });
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        let p = b.gate(&mut log).await.unwrap();
        assert!(p.contains("tests that belong to the files you edited (src/a.rs)") && p.contains(TESTS) && p.contains(" right: 2") && p.contains("Do not weaken") && !p.contains("test result"), "{p}");
        assert_eq!((log.fix_rounds, b.ran()), (1, vec![CHECK.to_string(), TESTS.to_string()]));
        b.edit(&mut log, "src/a.rs");
        assert_eq!(b.gate(&mut log).await, None, "the same failure again: enough");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran().len(), 2);
    }

    #[tokio::test]
    async fn no_time_and_no_tools_say_nothing_about_the_code() {
        let b = Bench::new(CRATE, |c| if c == CHECK { passed() } else { CheckRun { timed_out: true, ..Default::default() } });
        for turn in 1..=3 {
            let mut log = EditLog::default();
            b.edit(&mut log, "src/a.rs");
            assert_eq!(b.gate(&mut log).await, None);
            assert_eq!(b.ran().len(), if turn < 3 { 2 } else { 1 }, "turn {turn}: after two long runs the tests are left alone");
            assert_eq!(b.notices().len(), usize::from(turn < 3));
        }
        let b = Bench::new(CRATE, |_| CheckRun { code: Some(1), output: "cargo : The term 'cargo' is not recognized as the name of a cmdlet".into(), ..Default::default() });
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!((b.ran().len(), b.notices().len()), (1, 1));
        assert!(log.report().contains("could not run here"));
        // The PC's Python lacks a package of the project.
        let b = Bench::new(&[("pyproject.toml", ""), ("calc.py", ""), ("test_calc.py", "")], |c| if c.contains("pytest") { CheckRun { code: Some(2), output: "E   ModuleNotFoundError: No module named 'numpy'\n".into(), ..Default::default() } } else { passed() });
        let mut log = EditLog::default();
        b.edit(&mut log, "calc.py");
        assert_eq!(b.gate(&mut log).await, None);
        assert!(b.notices()[0].contains("numpy"));
        // No test collected is no failure.
        let b = Bench::new(&[("pyproject.toml", ""), ("test_calc.py", "")], |c| CheckRun { code: Some(if c.contains("pytest") { 5 } else { 0 }), ..Default::default() });
        let mut log = EditLog::default();
        b.edit(&mut log, "test_calc.py");
        assert_eq!(b.gate(&mut log).await, None);
        assert!(b.notices().is_empty());
        // compileall ends well when it has not found the file: nothing was looked at.
        let b = Bench::new(&[("pyproject.toml", ""), ("calc.py", "")], |_| CheckRun { code: Some(0), output: "Can't list 'C:\\\\p\\\\calc.py'\n".into(), ..Default::default() });
        let mut log = EditLog::default();
        b.edit(&mut log, "calc.py");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!((b.ran().len(), b.notices().len()), (1, 1));
        assert!(!log.proven() && log.report().contains("could not run here"));
        b.answers(|_| CheckRun { output: "Listing 'C:\\\\p'...\n".into(), ..passed() });
        b.edit(&mut log, "calc.py");
        assert_eq!(b.gate(&mut log).await, None);
        assert!(log.proven() && b.notices().is_empty());
    }

    /// The same broken file in two folders, looked at by the PC's own Python in
    /// whatever shell there is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_path_with_an_apostrophe_is_looked_at() {
        let top = std::env::temp_dir().join(format!("punibot-verify-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&top).unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = top.to_string_lossy().into_owned();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&top.join("s.sqlite3")).unwrap());
        let (_stop, cancel) = watch::channel(false);
        let mut seen = Vec::new();
        for name in ["plain", "O'Brien"] {
            let root = top.join(name);
            fs::create_dir_all(root.join(".git")).unwrap();
            fs::write(root.join("pyproject.toml"), "").unwrap();
            fs::write(root.join("a.py"), "def f(:\n").unwrap();
            let mut log = EditLog::default();
            log.record_edit(&root.join("a.py"), "");
            let check = log.pending(&cfg.tools.coding, &root).remove(0);
            let run = run_check(&state, &cfg, &check.kind.root, &check.command, 60, &cancel).await;
            let verdict = log.judge(&check, &run, 60, 2);
            seen.push((run.code, verdict.passed, run.output.contains("SyntaxError")));
        }
        let _ = fs::remove_dir_all(&top);
        assert!(!seen[0].1 && seen[0] == seen[1], "{seen:?}");
    }

    #[tokio::test]
    async fn stop_ends_the_gate() {
        let b = Bench::new(CRATE, |_| fails("error: x\n --> src\\a.rs:1:1\n"));
        b.stop.store(true, Ordering::SeqCst);
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!((b.ran().len(), log.fix_rounds), (1, 0));
    }

    /// The user writes while the second check runs, which puts it off.
    #[tokio::test]
    async fn what_had_ended_before_the_rest_was_put_off_counts() {
        let b = Bench::new(CRATE, |_| passed());
        b.put("tool.py", "");
        b.put("pyproject.toml", "");
        let writes_during_the_second = |first: fn() -> CheckRun| {
            let stop = b.stop.clone();
            b.answers(move |c| {
                if c == CHECK {
                    return first();
                }
                stop.store(true, Ordering::SeqCst);
                CheckRun::default()
            });
        };
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        b.edit(&mut log, "tool.py");
        writes_during_the_second(|| fails("error: x\n --> src\\a.rs:1:1\n"));
        let p = b.gate(&mut log).await.expect("what failed is said");
        assert!(p.contains("error: x") && p.contains("Fix round 1 of 2"), "{p}");
        assert_eq!((b.ran().len(), log.fix_rounds), (2, 1));
        // One that has passed does not run again behind the answer.
        b.edit(&mut log, "src/b.rs");
        writes_during_the_second(passed);
        b.stop.store(false, Ordering::SeqCst);
        assert_eq!(b.gate(&mut log).await, None);
        assert_eq!(b.ran().len(), 2);
        b.answers(|_| passed());
        b.stop.store(false, Ordering::SeqCst);
        assert_eq!(b.gate(&mut log).await, None);
        let ran = b.ran();
        assert!(ran.iter().any(|c| c.contains("compileall")) && !ran.contains(&CHECK.to_string()), "{ran:?}");
    }

    #[tokio::test]
    async fn a_command_of_the_users_own_gets_its_rounds() {
        let b = Bench::new(&[], |_| CheckRun { code: Some(1), output: "ok.txt is missing".into(), ..Default::default() });
        let cfg = CodingToolsConfig { verify_command: "check.cmd".into(), ..Default::default() };
        let mut log = EditLog::default();
        b.edit(&mut log, "a.txt");
        let p = gate(&mut log, &cfg, &b.root, &b).await.unwrap();
        assert!(p.contains("ok.txt is missing") && p.contains("Fix round 1 of 2") && p.contains("`check.cmd`"), "{p}");
    }

    #[tokio::test]
    async fn a_second_look_is_for_work_nothing_has_shown() {
        let b = Bench::new(CRATE, |_| passed());
        let (one, many) = ("fix a.rs", "1. fix a.rs\n2. fix b.rs\n3. tell me why");
        let mut log = EditLog::default();
        b.edit(&mut log, "src/a.rs");
        assert!(!log.proven() && log.needs_second_look(one, false));
        assert_eq!(b.gate(&mut log).await, None);
        assert!(log.proven() && !log.needs_second_look(one, false) && !log.needs_second_look(many, false), "one file, checked");
        b.edit(&mut log, "src/b.rs");
        b.edit(&mut log, "src/z.rs");
        assert!(log.needs_second_look(one, false), "edited after the check");
        log.note_command(&b.root, "cargo test", SystemTime::now());
        assert!(!log.needs_second_look(one, false) && log.needs_second_look(many, false), "three files for three wishes");
        assert!(!log.needs_second_look(many, true), "each of them stood in a list that is done");
        // The check passes, the tests do not: that shows nothing.
        b.answers(|c| if c == CHECK { passed() } else { fails("test a::t ... FAILED\nerror: test failed\n") });
        b.edit(&mut log, "src/a.rs");
        assert!(b.gate(&mut log).await.is_some());
        assert!(!log.proven() && log.needs_second_look(one, false));
    }
}
