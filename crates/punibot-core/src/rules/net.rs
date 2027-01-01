//! The net around a call of a tool.
//!
//! What a rule forbids is found by reading the call before it runs
//! (`actions`). What nobody can read is caught here: every process of a
//! command is looked at before it does anything (`process`), the files a rule
//! keeps closed are held by Windows itself while it runs (`locks`), and what
//! could not be held off is undone. The model finds it at the end of the
//! result, the owner in a notice.
//!
//! A command that goes on in the background keeps its net, and so do programs
//! that outlive it: their processes are looked at as long as they live, their
//! files are held for ten minutes at most. A server lets go of them at once, a
//! program with a window too, and tools that only wait for the next build. The
//! files that hold the rules are free as soon as the call has returned: the
//! owner may want to save them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use super::actions::{self, Call, Command};
use super::checks::Check;
use super::locks::{self, Closed, Files, Manner, Undone, Whose};
use super::process::{self, Ban, Watch};
use super::{Guard, Kind, Rule, Violation};
use crate::channels::{company, Company};
use crate::coding::command_risk::{self, Run};
use crate::config::config_path;
use crate::proc::{Diary, Job, Warden};
use crate::tools::{execute_tool, ToolCtx, ToolExecutionResult};

/// How long the files of a command in the background are held at most.
const HELD_FOR: Duration = Duration::from_secs(600);
/// How often it is looked what goes on while nobody waits for it.
const EVERY: Duration = Duration::from_secs(3);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the net has to say about a step.
#[derive(Debug, Clone, Default)]
pub struct Told {
    /// Rules that were about to be broken, or were and it was undone.
    pub broke: Vec<Violation>,
    /// For the model, at the end of the result.
    pub lines: Vec<String>,
    /// For the owner.
    pub notices: Vec<String>,
}

impl Told {
    fn add(&mut self, more: Told) {
        self.broke.extend(more.broke);
        self.lines.extend(more.lines);
        self.notices.extend(more.notices);
    }

    fn undone(&mut self, u: Undone) {
        self.notices.push(u.notice);
        // (It may have been the owner himself: no rule is broken by that.)
        if !u.its {
            self.lines.push(format!("({}. {}.)", u.violation.problem, u.violation.fix));
            return;
        }
        self.lines.push(process::told(&u.violation, true));
        self.broke.push(u.violation);
    }

    /// The same of settings that could not be put back yet ([`Stuck`]).
    fn stuck(&mut self, u: Undone) {
        self.notices.push(u.notice);
        self.lines.push(format!("(Not undone yet: {}. Fix: {}.)", u.violation.problem, u.violation.fix));
        self.broke.extend(u.its.then_some(u.violation));
    }
}

/// What holds for one call.
struct Plan {
    bans: Vec<Ban>,
    closed: Vec<Closed>,
    /// What the owner was asked about and allowed.
    allowed: Vec<Closed>,
    manner: Manner,
    command: String,
    /// The files the rules stand in.
    rules: Vec<PathBuf>,
    project: PathBuf,
    /// Folders outside of it the command works in.
    elsewhere: Vec<PathBuf>,
    workspace: PathBuf,
    /// The chat; empty for a check nobody asked for.
    owner: String,
}

/// The net around one command, from its first process to its last.
pub struct Net {
    watch: Arc<Watch>,
    files: Mutex<Option<Files>>,
    settings: Mutex<Option<Saved>>,
    /// What its command does, as far as it runs in a job somebody knows.
    doings: Mutex<Doings>,
    told: Mutex<Told>,
    owner: String,
    /// Its processes are looked at.
    watched: AtomicBool,
    /// A session of `exec` has it, and ends it.
    started: AtomicBool,
    server: AtomicBool,
    over: AtomicBool,
    /// Nobody waits for its command.
    loose: AtomicBool,
    /// How often its call has returned while it went on: one task looks after it.
    round: AtomicUsize,
    /// What is left of one that was broken off: it is not tried twice.
    remains: bool,
}

/// Programs a command left running when it ended.
struct Left {
    owner: String,
    watch: Arc<Watch>,
    job: Arc<Job>,
    running: bool,
    /// Something of the agent's or the project's own is among them.
    code: bool,
    /// The settings it must leave as they are.
    settings: Option<Saved>,
    /// The files they are kept from, and since when.
    files: Option<Files>,
    since: Instant,
}

static LEFT: Mutex<Vec<Left>> = Mutex::new(Vec::new());
/// What came to light after the call it belongs to had returned.
static LATE: Mutex<Vec<(String, Told)>> = Mutex::new(Vec::new());
/// Commands nobody waits for: how many there are, and when one ended last.
/// While they run nothing keeps them from the files the rules stand in.
static LOOSE: Mutex<(usize, Option<SystemTime>)> = Mutex::new((0, None));

/// Notes which of the programs left running have ended, and forgets those with
/// nothing left to tell. True: some are still at it.
fn look_after(left: &mut Vec<Left>) -> bool {
    for l in left.iter_mut().filter(|l| l.running && !l.job.is_running()) {
        l.running = false;
        if l.code {
            lock(&LOOSE).1 = Some(SystemTime::now());
        }
    }
    left.retain(|l| l.running || l.files.is_some() || l.settings.is_some() || l.watch.has_news());
    left.iter().any(|l| l.running)
}

/// Looks every few seconds which of them have ended, as long as there are any,
/// and lets go of their files then.
async fn keep_looking() {
    loop {
        tokio::time::sleep(EVERY).await;
        let (goes_on, over) = {
            let mut left = lock(&LEFT);
            // (Who made a file is told by what they did then, as with a command.)
            left.iter().filter(|l| l.files.is_some() || l.settings.is_some()).for_each(|l| _ = l.job.note());
            let goes_on = look_after(&mut left);
            let mut over = Vec::new();
            for l in left.iter_mut().filter(|l| !l.running || l.since.elapsed() > HELD_FOR) {
                if let Some(mut files) = l.files.take() {
                    files.diary = l.watch.did_so_far();
                    over.push((l.owner.clone(), files));
                }
            }
            (goes_on, over)
        };
        settings_of_left().await;
        let _ = tokio::task::spawn_blocking(super::change::look).await;
        for (owner, files) in over {
            // (They were seen, but nobody asked what they ran.)
            let mut told = Told::default();
            undo(files, true).await.into_iter().flat_map(|(_, undone)| undone).for_each(|u| told.undone(u));
            if !told.lines.is_empty() {
                lock(&LATE).push((owner, told));
            }
        }
        if !goes_on {
            return;
        }
    }
}

/// Puts back what programs left running did to the settings: at once, for PUNI
/// may be closed before they end.
async fn settings_of_left() {
    let all: Vec<(Arc<Job>, String, Saved)> = lock(&LEFT).iter_mut().filter_map(|l| Some((l.job.clone(), l.owner.clone(), l.settings.take()?))).collect();
    for (job, owner, mut saved) in all {
        if let Some((u, back)) = saved.set_right(&Doings::of(&job)).await {
            crate::config::tell_put_back(u.notice.clone());
            let mut told = Told::default();
            if back { told.undone(u) } else { told.stuck(u) }
            lock(&LATE).push((owner, told));
        }
        // (One that has ended is looked at this last time.)
        if let Some(l) = lock(&LEFT).iter_mut().find(|l| l.running && Arc::ptr_eq(&l.job, &job)) {
            l.settings = Some(saved);
        }
    }
}

/// Lets go of files and undoes what could not be held off. They come back: what
/// was held explains why a command failed.
async fn undo(mut files: Files, code: bool) -> Option<(Files, Vec<Undone>)> {
    let done = tokio::task::spawn_blocking(move || {
        let undone = files.after(code);
        (files, undone)
    });
    let done = done.await.ok();
    locks::forget_later();
    done
}

/// Whether something of the agent's ran with nobody waiting for it at `t`, or
/// has done so since.
pub(super) fn unattended_since(t: SystemTime) -> bool {
    let running = {
        let mut left = lock(&LEFT);
        look_after(&mut left);
        left.iter().any(|l| l.running && l.code)
    };
    let l = lock(&LOOSE);
    running || l.0 > 0 || l.1.is_some_and(|ended| ended >= t)
}

impl Net {
    async fn new(plan: Plan) -> Arc<Self> {
        let net = Arc::new(Self::around(Arc::new(Watch::new(plan.bans.clone(), &plan.project)), &plan.owner));
        net.hold(plan).await;
        net
    }

    fn around(watch: Arc<Watch>, owner: &str) -> Self {
        let no = || AtomicBool::new(false);
        Self { watch, files: Mutex::default(), settings: Mutex::default(), doings: Mutex::default(), told: Mutex::default(), owner: owner.to_string(), watched: no(), started: no(), server: no(), over: no(), loose: no(), round: AtomicUsize::new(0), remains: false }
    }

    async fn hold(&self, plan: Plan) {
        *lock(&self.settings) = Some(Saved::now(!plan.rules.is_empty(), process::is_handed_on(&plan.command)));
        locks::waive(&plan.allowed);
        if plan.closed.is_empty() && plan.rules.is_empty() {
            return;
        }
        let (at, closes) = (plan.project.clone(), !plan.closed.is_empty());
        let found = tokio::task::spawn_blocking(move || {
            let mut files = Files::hold(plan.closed, &plan.rules, &plan.project, &plan.elsewhere, &plan.workspace, plan.manner);
            files.command = plan.command;
            files.save_copies();
            files
        });
        let Ok(files) = found.await else { return };
        self.watch.beside(Some(files.held.clone()));
        // Whose code runs: a build's own work is not undone, and what a tool
        // leaves behind is not kept from the files.
        if closes {
            self.watch.note_code();
        }
        for (said, left) in files.more.iter().filter(|_| !self.owner.is_empty()) {
            // (The model once in every chat, or it would rely on them being held.)
            if super::once(format!("{}\n{}\n{said}", self.owner, at.display())) {
                let some = left.map_or_else(|| "Not all files".to_string(), |n| format!("Not all files ({n} are left over)"));
                lock(&self.told).lines.push(format!("({some} under the owner's rule \"{said}\" could be guarded while this ran, for there are too many of them. It holds for them all the same: let no command and no program break it.)"));
            }
            if super::once(format!("{}\n{said}", at.display())) {
                lock(&self.told).notices.push(match left {
                    Some(n) => say!(
                        "{n} files under the rule “{said}” are more than PUNI can guard while a command runs (those changed last come first): there it only stops what it can read in the command",
                        "Còn {n} tệp thuộc quy tắc “{said}” vượt quá số tệp PUNI giữ được trong lúc chạy lệnh (tệp mới sửa được giữ trước): với các tệp đó chỉ chặn được điều đọc thấy trong câu lệnh"
                    ),
                    None => say!(
                        "More files fall under the rule “{said}” than can be held while a command runs: there PUNI only stops what it can read in the command",
                        "Quy tắc “{said}” có nhiều tệp hơn mức PUNI giữ được trong lúc chạy lệnh: ở đó chỉ chặn được điều đọc thấy trong câu lệnh"
                    ),
                });
            }
        }
        *lock(&self.files) = Some(files);
    }

    /// Something is typed into its command: the rules as they are now.
    async fn again(&self, mut plan: Plan) {
        // `ls` in a shell in which a script still runs: that one is kept from
        // the files as before.
        let before = lock(&self.files).as_ref().filter(|_| plan.manner.looks).and_then(Files::keeps);
        if let Some((closed, elsewhere, manner, command)) = before {
            (plan.closed, plan.elsewhere, plan.command) = (closed, elsewhere, command);
            plan.manner = Manner { looks: true, ..manner };
        }
        self.close().await;
        self.watch.follow(plan.bans.clone());
        self.attended();
        let handed_on = lock(&self.settings).as_ref().is_some_and(|s| s.handed_on);
        self.hold(plan).await;
        // (What ran in it before may still do so.)
        lock(&self.settings).iter_mut().for_each(|s| s.handed_on |= handed_on);
    }

    /// Who looks at the processes, when a rule speaks about any and nobody
    /// does yet.
    pub fn warden(&self) -> Option<Arc<dyn Warden>> {
        (self.watch.is_needed() && !self.watched.swap(true, Ordering::SeqCst)).then(|| self.watch.clone() as Arc<dyn Warden>)
    }

    /// A session has this net and ends it. `ids`: what runs in it already.
    pub fn started(&self, ids: &[u32]) {
        self.watch.knows(ids);
        self.started.store(true, Ordering::SeqCst);
    }

    /// Its command runs in this job.
    pub fn runs_in(&self, job: &Arc<Job>) {
        *lock(&self.doings) = Doings::of(job);
    }

    /// What the command and all it started did, and when.
    pub fn keeps(&self, diary: Option<Diary>) {
        if let Some(f) = lock(&self.files).as_mut() {
            f.diary = diary;
        }
    }

    /// Its command turned out to be a server.
    pub fn serves(&self) {
        self.server.store(true, Ordering::SeqCst);
    }

    async fn close(&self) {
        let Some(mut files) = lock(&self.files).take() else { return };
        // (Its command may go on: then what it has done until now. And only the
        // watch knows whether somebody else did a part of it.)
        files.diary = self.watch.did_so_far().or(files.diary.take());
        // (Unseen, it may have been anything.)
        let code = self.watch.ran_code() || !self.watched.load(Ordering::SeqCst);
        let Some((files, undone)) = undo(files, code).await else { return };
        *lock(&self.files) = Some(files);
        undone.into_iter().for_each(|u| lock(&self.told).undone(u));
    }

    /// Its command is over. `left`: the job of what still runs of it.
    pub async fn end(&self, left: Option<&Arc<Job>>) {
        if self.over.swap(true, Ordering::SeqCst) {
            return;
        }
        self.watch.command_ended();
        self.close().await;
        self.check_settings(false).await;
        self.attended();
        if let Some(job) = left.filter(|j| j.is_running()) {
            // What it left running is kept from the files as it was itself, but
            // not what was opened for the owner, nor a tool that only waits for
            // the next build.
            let code = self.watch.leaves_code(&job.programs());
            let stays = code && !self.server.load(Ordering::SeqCst) && !job.has_window_program();
            let again = lock(&self.files).as_ref().filter(|_| stays).and_then(Files::same_again);
            let files = match again {
                Some(hold) => tokio::task::spawn_blocking(hold).await.ok(),
                None => None,
            };
            files.iter().for_each(|f| self.watch.tell(&f.held));
            let settings = lock(&self.settings).take().filter(|_| code);
            let mut left = lock(&LEFT);
            // One task looks when they end, as long as there are any.
            if !left.iter().any(|l| l.running || l.files.is_some()) {
                tokio::spawn(keep_looking());
            }
            left.push(Left { owner: self.owner.clone(), watch: self.watch.clone(), job: job.clone(), running: true, code, settings, files, since: Instant::now() });
        }
    }

    fn attended(&self) {
        if self.loose.swap(false, Ordering::SeqCst) {
            let mut l = lock(&LOOSE);
            *l = (l.0.saturating_sub(1), Some(SystemTime::now()));
        }
    }

    /// The call has returned, and its command goes on.
    async fn goes_on(self: &Arc<Self>) {
        self.check_settings(false).await;
        if !self.loose.swap(true, Ordering::SeqCst) {
            lock(&LOOSE).0 += 1;
        }
        // (It may have ended this very moment.)
        if self.over.load(Ordering::SeqCst) {
            return self.attended();
        }
        if let Some(f) = lock(&self.files).as_ref() {
            f.drop_rules();
        }
        let serves = self.server.load(Ordering::SeqCst);
        if serves {
            self.close().await;
        }
        let (net, round) = (Arc::downgrade(self), self.round.fetch_add(1, Ordering::SeqCst) + 1);
        tokio::spawn(async move {
            let (began, mut holds) = (Instant::now(), !serves);
            loop {
                tokio::time::sleep(EVERY).await;
                let Some(net) = net.upgrade().filter(|n| !n.over.load(Ordering::SeqCst) && n.round.load(Ordering::SeqCst) == round) else { return };
                net.check_settings(true).await;
                let _ = tokio::task::spawn_blocking(super::change::look).await;
                if holds && began.elapsed() > HELD_FOR {
                    holds = false;
                    net.close().await;
                }
            }
        });
    }

    /// `unseen`: nobody waits for the command, and what is said of it here would
    /// be read once it is over.
    async fn check_settings(&self, unseen: bool) {
        let Some(mut saved) = lock(&self.settings).take() else { return };
        let doings = lock(&self.doings).clone();
        let undone = saved.set_right(&doings).await;
        *lock(&self.settings) = Some(saved);
        if let Some((u, back)) = undone {
            if unseen {
                crate::config::tell_put_back(u.notice.clone());
            }
            let mut told = lock(&self.told);
            if back { told.undone(u) } else { told.stuck(u) }
        }
    }

    /// What has come together since this was asked last. `output`: what the
    /// command printed.
    pub fn take(&self, output: &str, failed: bool) -> Told {
        let mut told = std::mem::take(&mut *lock(&self.told));
        told.add(stops(self.watch.take()));
        // (A program that was stopped is reason enough for a failure.)
        let why = lock(&self.files).as_ref().and_then(|f| f.explain(output, failed && told.broke.is_empty()));
        if let Some((line, tried)) = why {
            told.lines.push(line);
            if let Some(v) = tried {
                told.notices.push(notice(std::slice::from_ref(&v)));
                told.broke.push(v);
            }
        }
        told
    }
}

/// Puts back what was gone or changed against a rule when PUNI ended in the
/// middle of a command, and tells the owner. Once, at the start.
pub fn put_back_left() {
    locks::put_back_left().into_iter().for_each(crate::config::tell_put_back);
}

impl Net {
    /// PUNI is ending, and no task is run any more: what the command did to the
    /// files is undone here and now, and the owner hears of it at the next start.
    fn settle(&self) {
        let Some(mut files) = lock(&self.files).take() else { return };
        // It ends with PUNI anyway, and must not go on behind this.
        if let Some(job) = lock(&self.doings).job.upgrade() {
            job.terminate();
            let began = Instant::now();
            while job.is_running() && began.elapsed() < Duration::from_millis(500) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // (The last it did belongs into its notes, too.)
            job.note();
        }
        files.diary = self.watch.did_so_far().or(files.diary.take());
        let code = self.watch.ran_code() || !self.watched.load(Ordering::SeqCst);
        files.after(code).iter().for_each(|u| locks::tell_later(&u.notice));
    }
}

impl Drop for Net {
    /// The call was broken off (Stop): what its command did is undone all the
    /// same, and told with the next call.
    fn drop(&mut self) {
        self.attended();
        if self.over.load(Ordering::SeqCst) {
            return;
        }
        // (When PUNI quits, the task below is dropped as soon as it is made.)
        let Some(rt) = tokio::runtime::Handle::try_current().ok().filter(|_| !self.remains) else { return self.settle() };
        let mut net = Self::around(self.watch.clone(), &self.owner);
        net.remains = true;
        std::mem::swap(&mut net.files, &mut self.files);
        std::mem::swap(&mut net.settings, &mut self.settings);
        std::mem::swap(&mut net.doings, &mut self.doings);
        std::mem::swap(&mut net.told, &mut self.told);
        rt.spawn(async move {
            net.end(None).await;
            let told = net.take("", false);
            if !told.lines.is_empty() || !told.notices.is_empty() {
                lock(&LATE).push((net.owner.clone(), told));
            }
        });
    }
}

fn stops(broke: Vec<Violation>) -> Told {
    if broke.is_empty() {
        return Told::default();
    }
    Told { lines: broke.iter().map(|v| process::told(v, false)).collect(), notices: vec![notice(&broke)], broke }
}

/// What the owner is told of a step the rules stopped, here as everywhere.
fn notice(broke: &[Violation]) -> String {
    say!("A step was stopped because it breaks a rule ({})", "Đã chặn một bước vì trái quy tắc ({})", super::names(broke))
}

/// What came to light of this chat's earlier commands, and what programs did
/// that they had left running.
fn late(owner: &str) -> Told {
    let mut told = Told::default();
    let mut left = lock(&LEFT);
    left.iter().filter(|l| l.owner == owner).for_each(|l| told.add(stops(l.watch.take())));
    look_after(&mut left);
    lock(&LATE).retain_mut(|(o, t)| {
        let its = o == owner;
        if its {
            told.add(std::mem::take(t));
        }
        !its
    });
    told
}

// ------------------------------------------------------------- the settings

/// What a command does, to tell its work from what the owner does beside it.
#[derive(Clone, Default)]
struct Doings {
    job: Weak<Job>,
    notes: Option<Arc<Mutex<Diary>>>,
}

impl Doings {
    fn of(job: &Arc<Job>) -> Self {
        Self { job: Arc::downgrade(job), notes: Some(job.diary()) }
    }

    /// Until this moment; `None`: nobody noted it.
    fn so_far(&self) -> Option<Diary> {
        if let Some(job) = self.job.upgrade() {
            job.note();
        }
        let so_far = lock(self.notes.as_ref()?).clone();
        so_far.told()
    }

    /// Whether such a program is at work in it now.
    fn has(&self, is: impl Fn(&str) -> bool) -> bool {
        self.job.upgrade().is_some_and(|j| j.programs().iter().any(|(_, p)| is(&command_risk::program_name(&p.to_string_lossy()))))
    }

    /// It has opened an editor: what is saved there the owner has written.
    fn has_editor(&self) -> bool {
        const FOR_TEXT: &[&str] = &["notepad", "notepad++", "code", "code-insiders", "codium", "cursor", "windsurf", "subl"];
        self.has(|p| FOR_TEXT.contains(&p))
    }
}

/// `config.json` and the approvals as they were before a command. PUNI writes
/// the first one all the time, so it cannot be held; the second one may not
/// be there yet, and is not held once the call has returned. The owner may be
/// at the first one himself, in an editor: hooks are written nowhere else.
struct Saved {
    /// When it was looked at last and nothing of the owner's had been changed: what
    /// is found later was written since.
    at: Instant,
    since: SystemTime,
    config: Content,
    /// What the owner has written there meanwhile and is no JSON yet.
    unfinished: Content,
    /// Rules are in force.
    rules: bool,
    trust: Content,
    /// The command has its work done by somebody who is in none of its notes.
    handed_on: bool,
}

/// config.json as PUNI's own file tools wrote it last, or as it was put back
/// here (or will be, [`STUCK`]), and when. For the tools the owner is asked every
/// time.
static BY_RIGHT: Mutex<Option<(Instant, Option<Vec<u8>>)>> = Mutex::new(None);

pub(super) fn is_settings(path: &Path) -> bool {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    let file = config_path();
    name(path) == name(&file) && super::real_path(path) == super::real_path(&file)
}

pub(super) fn wrote_settings() {
    if let Some(now) = content(&config_path()) {
        *lock(&BY_RIGHT) = Some((Instant::now(), past_stuck(now)));
    }
}

/// File systems keep their own time, a tick behind.
const TICK: Duration = Duration::from_millis(50);

/// What a file holds, `Some(None)` when there is none; `None`: it cannot be read
/// now, and nothing follows from that.
type Content = Option<Option<Vec<u8>>>;

fn content(path: &Path) -> Content {
    match std::fs::read(path) {
        Ok(bytes) => Some(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// What settings say; `None`: they are gone, or no JSON.
fn said(settings: &Option<Vec<u8>>) -> Option<Value> {
    let b = settings.as_deref()?;
    serde_json::from_slice(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(b)).ok()
}

/// `config.json` with the owner's part of it changed by somebody else.
struct Changed {
    before: Option<Vec<u8>>,
    now: Option<Vec<u8>>,
    /// It is JSON still.
    whole: bool,
}

/// What of the two files somebody else than the owner changed: each as it was, and as
/// it was found.
struct Stuck {
    config: Option<(Option<Vec<u8>>, Option<Vec<u8>>)>,
    trust: Option<(Option<Vec<u8>>, Option<Vec<u8>>)>,
    /// The command did it, as far as that can be told. Else it may have been the owner.
    its: bool,
    /// The changed config.json is kept here.
    copy: Option<PathBuf>,
    since: Instant,
}

/// What could not be put back at once, for another program has the file open. One task
/// is at it as long as there is any ([`keep_trying`]); every net looks past it.
static STUCK: Mutex<Option<Arc<Stuck>>> = Mutex::new(None);

/// `now`, read from config.json, as it will be once what is stuck there has been put
/// back.
fn past_stuck(now: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let stuck = lock(&STUCK).clone();
    stuck.and_then(|s| s.settings_back(&now)).map_or(now, Some)
}

/// Whether something stands in config.json now that is still to be put back: until then
/// nobody takes what it says for the owner's word (`/restart`).
pub fn settings_wait() -> bool {
    content(&config_path()).is_some_and(|now| past_stuck(now.clone()) != now)
}

/// The approvals, in the same way.
fn approvals() -> Content {
    let now = content(&super::trust_store())?;
    let stuck = lock(&STUCK).clone();
    Some(stuck.as_ref().and_then(|s| s.approvals_back(&now)).cloned().unwrap_or(now))
}

/// Tries again until it can be put back, ten minutes at most: PUNI may be started anew
/// before another command runs.
async fn keep_trying() {
    loop {
        tokio::time::sleep(EVERY).await;
        let Some(stuck) = lock(&STUCK).clone() else { return };
        let (back, left) = crate::proc::aside(|| stuck.put_back());
        if !back.is_empty() {
            crate::config::tell_put_back(stuck.tell_back(&back.join(", ")));
        }
        let gives_up = !left.is_empty() && stuck.since.elapsed() > HELD_FOR;
        // (Another command may have changed more meanwhile.)
        if (left.is_empty() || gives_up) && lock(&STUCK).take_if(|s| Arc::ptr_eq(s, &stuck)).is_some() {
            if gives_up {
                // The commands that still run do not begin with it once more.
                wrote_settings();
                crate::config::tell_put_back(stuck.tell_given_up(&left.join(", ")));
            }
            return;
        }
    }
}

impl Stuck {
    /// config.json `now`, with what was changed there as it was before: only where it
    /// still stands so, for anything else is the owner's by now. `None`: nothing does.
    fn settings_back(&self, now: &Option<Vec<u8>>) -> Option<Vec<u8>> {
        let (before, found) = self.config.as_ref()?;
        let (Some(mut is), Some(bad)) = (said(now), said(found)) else { return before.clone().filter(|_| now == found) };
        let was = before.as_ref().map_or(Some(json!({})), |_| said(before))?;
        let still: Vec<&str> = Saved::OWN.into_iter().filter(|p| bad.pointer(p) != was.pointer(p) && is.pointer(p) == bad.pointer(p)).collect();
        if still.is_empty() {
            return None;
        }
        // Everything else in it may be newer settings.
        still.iter().for_each(|p| set(&mut is, p, was.pointer(p).cloned()));
        before.clone().filter(|_| is == was).or_else(|| serde_json::to_vec_pretty(&is).ok())
    }

    /// The approvals as they were, as long as `now` they are as they were found.
    fn approvals_back(&self, now: &Option<Vec<u8>>) -> Option<&Option<Vec<u8>>> {
        self.trust.as_ref().filter(|(_, found)| found == now && !super::is_saved(&super::trust_store())).map(|(before, _)| before)
    }

    /// Puts back what still stands there. Returns the files where that is done now, and
    /// those where it is not possible.
    fn put_back(&self) -> (Vec<&'static str>, Vec<&'static str>) {
        // (One at a time: they all write the same file beside it first.)
        static ONE: Mutex<()> = Mutex::new(());
        let _one = lock(&ONE);
        let (mut back, mut left) = (Vec::new(), Vec::new());
        if let Some((_, found)) = &self.config {
            let now = content(&config_path());
            // The owner may be in the middle of it, and the rest still stands there.
            let unfinished = matches!(&now, Some(now) if now.is_some() && said(now).is_none()) && said(found).is_some();
            match now.as_ref().map(|now| self.settings_back(now)) {
                Some(Some(bytes)) => {
                    let tmp = config_path().with_extension("json.back");
                    if std::fs::write(&tmp, &bytes).and_then(|_| crate::config::move_over(&tmp, &config_path())).is_ok() {
                        back.push("config.json");
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                        left.push("config.json");
                    }
                }
                Some(None) if !unfinished => {}
                _ => left.push("config.json"),
            }
        }
        if self.trust.is_some() {
            match content(&super::trust_store()).map(|now| self.approvals_back(&now).map(Self::put_approvals)) {
                Some(None) => {}
                Some(Some(true)) => back.push("rules-trust.json"),
                _ => left.push("rules-trust.json"),
            }
        }
        (back, left)
    }

    fn put_approvals(before: &Option<Vec<u8>>) -> bool {
        let store = super::trust_store();
        let _open = super::let_go(&store);
        match before {
            // (As often as `move_over` tries.)
            Some(before) => (0..9).any(|n| {
                std::thread::sleep(Duration::from_millis(if n == 0 { 0 } else { 40 }));
                std::fs::write(&store, before).is_ok()
            }),
            // First out of its place, then where such files are kept.
            None => {
                let out = store.with_extension("json.back");
                crate::config::move_over(&store, &out).is_ok_and(|_| locks::aside(&out, Path::new("rules-trust.json")).is_some() || out.exists())
            }
        }
    }

    /// Leaves it to [`keep_trying`], with what may wait there already.
    fn hand_over(mut self) {
        let mut stuck = lock(&STUCK);
        if let Some(s) = stuck.as_deref() {
            self.config = self.config.or_else(|| s.config.clone());
            self.trust = self.trust.or_else(|| s.trust.clone());
            self.copy = self.copy.or_else(|| s.copy.clone());
            self.its &= s.its;
        }
        if stuck.replace(Arc::new(self)).is_none() {
            tokio::spawn(keep_trying());
        }
    }

    /// For the owner: who changed it.
    fn by(&self) -> String {
        if self.its {
            say!("A command had changed them", "Trước đó một lệnh đã sửa chúng")
        } else {
            say!("They had been changed while a command ran, by the command or by you", "Trước đó chúng bị sửa trong lúc chạy lệnh, không rõ là do lệnh hay do bạn")
        }
    }

    /// `what` has been put back at last.
    fn tell_back(&self, what: &str) -> String {
        let (by, copy) = (self.by(), self.copy.as_ref().map(|c| c.display().to_string()));
        let more = if self.its {
            copy.map(|c| say!(" (the changed file: {c})", " (bản bị sửa nằm ở {c})")).unwrap_or_default()
        } else {
            let kept = copy.map(|c| say!("your version is kept as {c}; ", "bản của bạn nằm ở {c}; ")).unwrap_or_default();
            say!(". If it was you: {kept}change {what} once more, then type /restart in a chat", ". Nếu chính bạn sửa thì {kept}hãy sửa lại {what}, rồi gõ /restart trong chat")
        };
        say!(
            "PUNI has now put back the settings in {what} that only you change (the rules, when PUNI asks, hooks). {by}, and until now another program had the file open{more}",
            "PUNI đã trả lại được những cài đặt chỉ bạn được đổi trong {what} (quy tắc, khi nào PUNI hỏi, hooks). {by}, còn tệp thì bị chương trình khác giữ đến giờ{more}"
        )
    }

    /// `what` stays as it is.
    fn tell_given_up(&self, what: &str) -> String {
        let by = self.by();
        let more = if self.its { String::new() } else { say!(". If it was you, type /restart in a chat instead: then your change counts", ". Nếu chính bạn sửa thì chỉ cần gõ /restart trong chat để dùng bản sửa đó") };
        say!(
            "For ten minutes PUNI could not put back the settings in {what} that only you change (the rules, when PUNI asks, hooks), and it tries no longer: another program still has the file open. {by}, and they hold like this once PUNI is started anew, if not before. Close that program, look at Settings → Rules and press Save there: PUNI then writes the settings it is running with into config.json{more}",
            "Suốt mười phút PUNI không trả lại được những cài đặt chỉ bạn được đổi trong {what} (quy tắc, khi nào PUNI hỏi, hooks), nên thôi không thử nữa: tệp vẫn bị một chương trình khác mở. {by}, và bản bị sửa sẽ có hiệu lực chậm nhất là khi PUNI khởi động lại. Hãy đóng chương trình đó, mở Cài đặt → Quy tắc xem lại rồi bấm Lưu: PUNI sẽ ghi lại config.json theo cài đặt đang chạy{more}"
        )
    }
}

impl Saved {
    /// The settings a command must not change: the switches of the rules, when
    /// the owner is asked, and the commands of his that run beside every step.
    const OWN: [&'static str; 3] = ["/rules", "/tools/coding/approval", "/tools/coding/hooks"];

    fn now(rules: bool, handed_on: bool) -> Self {
        Self { at: Instant::now(), since: SystemTime::now(), config: content(&config_path()).map(past_stuck), unfinished: None, rules, trust: approvals(), handed_on }
    }

    /// Puts back what was changed, and goes by what the owner saved meanwhile. False
    /// beside it: that is not possible now, and [`keep_trying`] is at it.
    async fn set_right(&mut self, doings: &Doings) -> Option<(Undone, bool)> {
        let mut undone = None;
        if self.changed().is_some() || self.trusts_itself() {
            // Settings may be saving at this very moment.
            tokio::time::sleep(Duration::from_millis(150)).await;
            let at = (Instant::now(), SystemTime::now());
            let mut changed = self.changed().map(|c| (self.who(&c, doings), c));
            if let Some((_, c)) = changed.take_if(|(whose, _)| *whose == Whose::Others) {
                self.accept(at, c);
            }
            undone = crate::proc::aside(|| self.put_back(changed));
        }
        if undone.is_some() {
            *self = Self::now(self.rules, self.handed_on);
        } else if super::is_saved(&super::trust_store()) {
            self.trust = content(&super::trust_store());
        }
        undone
    }

    /// The settings as the owner left them last: before the command, or by what
    /// PUNI wrote for him since.
    fn left(&self) -> Content {
        let own = lock(&BY_RIGHT).clone().filter(|(at, _)| *at > self.at);
        let (at, config) = own.map_or_else(|| (self.at, self.config.clone()), |(at, c)| (at, Some(c)));
        crate::config::saved_since(at).map(|t| Some(t.into_bytes())).or(config)
    }

    /// What became of the owner's part of it since the last look. Where nothing
    /// did, the next look goes by this one.
    fn changed(&mut self) -> Option<Changed> {
        let at = (Instant::now(), SystemTime::now());
        let before = self.left()?;
        let now = content(&config_path())?;
        if self.unfinished.as_ref() == Some(&now) {
            self.since = at.1 - TICK;
            return None;
        }
        if now != before {
            let was = before.as_ref().map_or(Some(json!({})), |_| said(&before))?;
            let is = said(&past_stuck(now.clone()));
            let same = is.as_ref().is_some_and(|is| Self::OWN.iter().all(|p| is.pointer(p) == was.pointer(p)));
            if !same {
                return Some(Changed { before, now, whole: is.is_some() });
            }
        }
        self.goes_by(at, now);
        None
    }

    /// From now on what stands there now is what the owner has left. `at`: when it
    /// was read.
    fn goes_by(&mut self, at: (Instant, SystemTime), now: Option<Vec<u8>>) {
        (self.at, self.since) = (at.0, at.1 - TICK);
        (self.config, self.unfinished) = (Some(past_stuck(now)), None);
    }

    /// Who wrote what stands there now. Where no rule is in force the owner is not
    /// bothered for what only somebody who hides it could have done.
    fn who(&self, c: &Changed, doings: &Doings) -> Whose {
        let was = self.unfinished.as_ref().unwrap_or(&c.before).as_deref().unwrap_or_default();
        let whose = locks::who_wrote(&config_path(), was, c.now.as_deref(), self.since, doings.so_far().as_ref(), !self.rules);
        // (What a script in WSL or in a container writes nobody has noted.)
        let whose = if self.handed_on || doings.has(process::is_handed_on) { whose.max(Whose::Either) } else { whose };
        if whose != Whose::Others && doings.has_editor() { Whose::Others } else { whose }
    }

    /// The owner has changed it himself: so it stays. `at`: when it was read.
    fn accept(&mut self, at: (Instant, SystemTime), c: Changed) {
        if !c.whole {
            // He is not through with it, and nothing can be read out of it: what
            // comes next is compared with what he had before.
            (self.since, self.unfinished) = (at.1 - TICK, Some(c.now));
            return;
        }
        self.goes_by(at, c.now);
    }

    /// Somebody else than the owner approved a file, or took an approval back.
    fn trusts_itself(&self) -> bool {
        let store = super::trust_store();
        self.rules && matches!((&self.trust, approvals()), (Some(was), Some(is)) if *was != is) && !super::is_saved(&store)
    }

    /// `changed`: what of config.json, and who it was. False beside it: not all of it
    /// could be put back.
    fn put_back(&self, changed: Option<(Whose, Changed)>) -> Option<(Undone, bool)> {
        let trust = self.trusts_itself().then(|| (self.trust.clone().flatten(), content(&super::trust_store()).flatten()));
        let its = trust.is_some() || changed.as_ref().is_some_and(|(whose, _)| *whose == Whose::Its);
        let config = changed.map(|(_, c)| (c.before, c.now));
        let found = config.as_ref().map(|(_, now)| now.as_deref().unwrap_or_default());
        // It may be the owner's work, whoever it looks like.
        let copy = found.and_then(crate::config::keep_edited);
        let emptied = found.is_some_and(|now| now.trim_ascii().is_empty());
        let stuck = Stuck { config, trust, its, copy: copy.clone(), since: Instant::now() };
        let (back, left) = stuck.put_back();
        let what = [&back[..], &left[..]].concat();
        if what.is_empty() {
            return None;
        }
        if !left.is_empty() {
            stuck.hand_over();
        }
        if what.contains(&"config.json") {
            // (The nets of other commands go by it from then on.)
            wrote_settings();
        }
        Some((Self::tell(&what.join(", "), &left.join(", "), its, copy, emptied), left.is_empty()))
    }

    /// What is said of it. `left`: what could not be put back.
    fn tell(what: &str, left: &str, its: bool, copy: Option<PathBuf>, emptied: bool) -> Undone {
        let told = |problem: String, fix: &str| Violation { rule: "own settings".into(), problem, fix: fix.into(), kind: Kind::Words, ..Default::default() };
        let copy = copy.map(|c| c.display().to_string());
        if !left.is_empty() {
            let who = if its { "this command" } else { "this command or by the user" };
            let (by, more) = if its {
                (say!("were changed by it", "bị lệnh đó sửa"), String::new())
            } else {
                let kept = copy.map(|c| say!("your version is kept as {c}; ", "bản của bạn nằm ở {c}; ")).unwrap_or_default();
                (
                    say!("were changed, by the command or by you", "bị sửa, không rõ là do lệnh hay do bạn"),
                    say!(". If it was you: {kept}wait until PUNI says that they are put back, change {what} once more, then type /restart in a chat", ". Nếu chính bạn sửa thì {kept}đợi PUNI báo đã trả lại xong hãy sửa lại {what}, rồi gõ /restart trong chat"),
                )
            };
            return Undone {
                violation: told(format!("what {what} says about the rules, about when the user is asked, or about hooks was changed while this ran, by {who}, and {left} could not be put back, since another program has the file open; PUNI goes on trying"), "leave it as it is, and tell the user that it is not put back yet"),
                notice: say!(
                    "While a command ran, settings in {what} that only you change (the rules, when PUNI asks, hooks) {by}, and PUNI could not put {left} back: another program probably has the file open. PUNI goes on trying. Close that program, and do not start PUNI anew before that, or the changed settings hold{more}",
                    "Trong lúc chạy lệnh, những cài đặt chỉ bạn được đổi trong {what} (quy tắc, khi nào PUNI hỏi, hooks) {by}, và PUNI chưa trả lại được {left}: có lẽ một chương trình khác đang mở tệp này. PUNI vẫn đang thử lại. Hãy đóng chương trình đó, và đừng khởi động lại PUNI trước lúc ấy, nếu không các cài đặt bị sửa sẽ có hiệu lực{more}"
                ),
                its,
            };
        }
        if !its && emptied {
            return Undone {
                violation: told(format!("{what} was deleted or emptied while this ran, by this command or by the user, so it was put back"), "Leave it as it is; if the user did it, tell them to do so once more when this command is over"),
                notice: say!(
                    "While a command ran, {what} was deleted or emptied, by the command or by you. PUNI put it back as it was. If it was you: do it once more when the command is over",
                    "Trong lúc chạy lệnh, {what} bị xoá hoặc bị làm trống, không rõ là do lệnh hay do bạn. PUNI đã trả lại như cũ. Nếu chính bạn làm thì đợi lệnh xong hãy làm lại"
                ),
                its,
            };
        }
        if !its {
            let file = copy.as_ref().map(|c| format!(" (the changed file: {c})")).unwrap_or_default();
            let kept = copy.map(|c| say!("your version is kept as {c}; ", "bản của bạn nằm ở {c}; ")).unwrap_or_default();
            return Undone {
                violation: told(format!("what {what} says about the rules, about when PUNI asks, or about hooks was changed while this ran, by this command or by the user, so it was put back{file}"), "Leave it as it is; if the user changed it, tell them to do so once more when this command is over"),
                notice: say!(
                    "While a command ran, settings in {what} that only you change (the rules, when PUNI asks, hooks) were changed, by the command or by you. PUNI put them back. If it was you: {kept}change {what} once more when the command is over, then type /restart in a chat",
                    "Trong lúc chạy lệnh, những cài đặt chỉ bạn được đổi trong {what} (quy tắc, khi nào PUNI hỏi, hooks) bị sửa, không rõ là do lệnh hay do bạn. PUNI đã trả lại như cũ. Nếu chính bạn sửa thì {kept}đợi lệnh xong hãy sửa lại {what}, rồi gõ /restart trong chat"
                ),
                its,
            };
        }
        let kept = copy.map(|c| say!(" (the changed file: {c})", " (bản bị sửa nằm ở {c})")).unwrap_or_default();
        Undone {
            violation: told(format!("the command changed what {what} says about the rules, about when the user is asked, or about hooks; it was put back"), "leave it as it is, and tell the user that only they change it"),
            notice: say!("A command changed settings in {what} that only you change (the rules, when PUNI asks, hooks); PUNI put them back{kept}", "Một lệnh đã sửa những cài đặt chỉ bạn được đổi trong {what} (quy tắc, khi nào PUNI hỏi, hooks); PUNI đã trả lại như cũ{kept}"),
            its,
        }
    }
}

/// Sets what a JSON pointer names, or takes it out.
fn set(v: &mut Value, pointer: &str, to: Option<Value>) {
    let Some((up, last)) = pointer.rsplit_once('/') else { return };
    let mut at = v;
    for p in up.split('/').filter(|p| !p.is_empty()) {
        if to.is_none() && at.get(p).is_none() {
            return;
        }
        if !at.is_object() {
            *at = json!({});
        }
        at = &mut at[p];
    }
    if !at.is_object() {
        *at = json!({});
    }
    let Some(o) = at.as_object_mut() else { return };
    match to {
        Some(t) => o.insert(last.to_string(), t),
        None => o.remove(last),
    };
}

// ----------------------------------------------------------------- the calls

/// Programs that write what they write by themselves: lock files, `dist`,
/// another branch. Holding files against them would leave a build or a
/// checkout half done, which is worse than the change. What they are told to
/// do is read before they run.
const BUILDERS: &[&str] = &[
    "npm", "pnpm", "yarn", "bun", "pip", "pip3", "pipx", "uv", "poetry", "pipenv", "pdm", "hatch", "conda", "mamba", "cargo", "rustup", "rustc", "go", "dotnet", "nuget", "msbuild", "composer", "bundle", "gem", "mvn", "mvnw", "gradle", "gradlew", "sbt",
    "flutter", "dart", "make", "gmake", "mingw32-make", "nmake", "cmake", "ninja", "meson", "tsc", "vite", "webpack", "rollup", "esbuild", "parcel", "next", "nuxt", "turbo", "nx", "ng", "astro", "svelte-kit", "vue-cli-service", "tauri", "electron-builder",
    "docker", "docker-compose", "podman", "winget", "choco", "scoop", "git", "gh", "git-lfs", "svn", "hg",
    // (They want each file for themselves, and write nothing but their target.)
    "compress-archive", "expand-archive",
];
const FORMATTERS: &[&str] = &["prettier", "eslint", "biome", "stylelint", "black", "ruff", "isort", "gofmt", "goimports", "rustfmt", "clang-format", "dprint"];
/// Commands that only look, print or go somewhere.
const BYSTANDERS: &[&str] = &[
    "write-output", "write-host", "printf", "set-location", "push-location", "pop-location", "pushd", "popd", "get-location", "get-childitem", "get-content", "head", "tail", "grep", "egrep", "select-string", "findstr", "wc", "sort-object", "uniq",
    "select-object", "where-object", "measure-object", "format-table", "format-list", "out-string", "out-null", "out-host", "test", "[", "test-path", "true", "false", "date", "get-date", "sleep", "start-sleep", "export", "set", "unset", "which", "where",
    // (What stands in the blocks of these is read by itself.)
    "if", "else", "elseif", "foreach",
    "get-command", "get-item", "new-item", "mkdir", "md", "join-path", "split-path", "resolve-path", "chcp", "exit", "cut", "tr", "command", "clear-host", "cls", "wait",
];
/// Programs a person looks at files and changes them with.
const EDITORS: &[&str] = &["notepad", "notepad++", "code", "code-insiders", "codium", "cursor", "windsurf", "subl", "excel", "winword", "powerpnt", "soffice", "libreoffice", "mspaint", "chrome", "msedge", "firefox", "brave", "acrobat", "acrord32", "vlc"];
/// What Windows opens in another program instead of running it.
const DOCUMENTS: &[&str] = &["xlsx", "xls", "xlsm", "ods", "csv", "docx", "doc", "odt", "rtf", "pptx", "ppt", "pdf", "txt", "log", "md", "json", "xml", "html", "htm", "svg", "png", "jpg", "jpeg", "gif", "webp", "bmp", "mp3", "wav", "mp4", "mkv", "zip"];

/// Whether closed files are held while these commands run: not when they are
/// nothing but builds and package managers (see [`Manner::free`]).
pub(super) fn holds_files(commands: &[Command]) -> bool {
    let mut changes = commands.iter().filter(|c| c.typed() && c.changes).peekable();
    changes.peek().is_some() && !changes.any(only_builds)
}

/// The program of a run and its words, behind `NAME=value` and what only
/// starts it.
fn peeled(r: &Run) -> (String, Vec<&str>) {
    let mut words: Vec<&str> = std::iter::once(r.head.text.as_str()).chain(r.args.iter().map(|a| a.text.as_str())).collect();
    loop {
        let first = words.first().copied().unwrap_or("");
        let name = command_risk::program_name(first);
        let assigns = first.split_once('=').is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if !assigns && !matches!(name.as_str(), "env" | "cross-env" | "time" | "nohup" | "winpty" | "command") || words.len() < 2 {
            return (name, words.split_off(1.min(words.len())));
        }
        words.remove(0);
        while words.len() > 1 && words[0].starts_with('-') {
            words.remove(0);
        }
    }
}

fn builds(program: &str, args: &[&str]) -> bool {
    let plain: Vec<&str> = args.iter().copied().filter(|a| !a.starts_with('-')).collect();
    let sub = plain.first().copied().unwrap_or("");
    let rest = |n: usize| {
        let at = args.iter().position(|a| *a == plain[n - 1]).map_or(0, |i| i + 1);
        let tail: Vec<&str> = args[at..].iter().copied().skip_while(|a| a.starts_with('-')).collect();
        tail.split_first().is_some_and(|(p, a)| builds(&command_risk::program_name(p.split('@').next().filter(|n| !n.is_empty()).unwrap_or(p)), a))
    };
    match program {
        "npx" | "pnpx" | "bunx" | "uvx" => args.iter().position(|a| !a.starts_with('-')).is_some_and(|i| builds(&command_risk::program_name(args[i].split('@').next().filter(|n| !n.is_empty()).unwrap_or(args[i])), &args[i + 1..])),
        "npm" | "pnpm" | "yarn" if matches!(sub, "exec" | "dlx" | "x") => rest(1),
        "uv" | "poetry" | "pipenv" | "pdm" | "hatch" | "conda" | "mamba" if sub == "run" => rest(1),
        // The project's own program.
        "cargo" | "go" | "dotnet" | "flutter" | "dart" if sub == "run" => false,
        "bun" | "deno" if sub.contains('.') => false,
        "python" | "python3" | "py" => args.windows(2).any(|w| w[0] == "-m" && (matches!(w[1], "pip" | "build" | "venv" | "compileall" | "virtualenv" | "ensurepip") || FORMATTERS.contains(&w[1]))),
        "git" => git_alone(args),
        p if FORMATTERS.contains(&p) => !plain.iter().any(|a| Path::new(a).extension().is_some()),
        p => BUILDERS.contains(&p),
    }
}

/// Whether Git only does what is its own business: another branch, what others
/// wrote. Not when it is given files, or throws away what nobody has committed
/// yet. (Where that is a guess, being wrong only costs a comparison.)
fn git_alone(args: &[&str]) -> bool {
    let words = process::git_words(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let has = |options: &[&str]| args.iter().any(|a| options.contains(a));
    match words.split_first() {
        Some((&("mv" | "rm" | "clean" | "apply" | "am" | "read-tree" | "checkout-index"), _)) => false,
        Some((&("cherry-pick" | "revert"), _)) => !has(&["-n", "--no-commit"]),
        Some((&"reset", _)) => !has(&["--hard"]),
        Some((&"stash", rest)) => matches!(rest.first(), Some(&("pop" | "apply" | "list" | "show" | "drop" | "clear" | "branch" | "create" | "store"))),
        Some((&"checkout", rest)) => has(&["-b", "-B", "--orphan"]) || !has(&["--", "-f", "--force"]) && matches!(rest, [one] if *one != "." && Path::new(one).extension().is_none()),
        Some((&"switch", _)) => !has(&["-f", "--force", "--discard-changes"]),
        Some((&"restore", _)) => has(&["--staged", "-S"]) && !has(&["--worktree", "-W"]),
        _ => true,
    }
}

/// Whether something is only opened for a person, who works in it himself: a
/// document or a page in its program, an editor.
fn opens(r: &Run, program: &str, args: &[&str]) -> bool {
    let ending = |t: &str| Path::new(t).extension().map(|e| e.to_string_lossy().to_lowercase());
    let shown = |t: &str| t.starts_with("http://") || t.starts_with("https://") || ending(t).is_some_and(|e| DOCUMENTS.contains(&e.as_str()));
    match program {
        // (What it starts is a run of its own, but its output may go to a file.)
        "start-process" => !args.iter().any(|a| a.to_lowercase().starts_with("-r")),
        // A folder has no ending, a program has one.
        "invoke-item" | "explorer" | "open" | "xdg-open" => !args.is_empty() && args.iter().all(|a| shown(a) || ending(a).is_none()),
        p => EDITORS.contains(&p) && !args.contains(&"agent") && !super::closed::works_unseen(args.iter().copied()) || args.is_empty() && shown(&r.head.text),
    }
}

/// Whether every part of a command only looks or opens something, or is `other`.
fn made_of(c: &Command, other: impl Fn(&str, &[&str]) -> bool) -> bool {
    let shell = |r: &Run| matches!(r.program.as_str(), "bash" | "sh" | "zsh" | "cmd" | "powershell" | "pwsh") && r.args.iter().any(|a| matches!(a.text.to_ascii_lowercase().as_str(), "-c" | "-lc" | "/c" | "//c" | "-command"));
    // `(Get-Item a.zip).Length`: what stands in the brackets is a run of its own.
    const PROPERTIES: &[&str] = &["length", "count", "fullname", "name", "basename", "extension", "exists", "lastwritetime", "creationtime", "directoryname", "hash", "path", "sum", "lines", "version"];
    let property = |r: &Run| r.writes.is_empty() && r.head.text.strip_prefix('.').is_some_and(|p| PROPERTIES.contains(&p.to_ascii_lowercase().as_str()));
    !c.runs.is_empty()
        && command_risk::segments(&c.text, c.dialect).1
        && c.runs.iter().all(|r| {
            let (program, args) = peeled(r);
            property(r) || !r.dynamic && (shell(r) || r.writes.is_empty() && (BYSTANDERS.contains(&program.as_str()) || opens(r, &program, &args)) || other(&program, &args))
        })
}

/// Whether a command consists of builds, package managers, formatters over the
/// whole project and Git, and of what only looks beside them.
fn only_builds(c: &Command) -> bool {
    made_of(c, builds)
}

/// The number of an entry of the stash: `stash@{1}`, `1`; without one it is the
/// newest.
fn entry_of(word: &str) -> usize {
    let name = word.strip_prefix("refs/").unwrap_or(word);
    let number = name.strip_prefix("stash@{").and_then(|n| n.strip_suffix('}')).unwrap_or(name);
    number.parse().unwrap_or(0)
}

/// What a command that is kept from files does besides.
fn manner(commands: &[Command]) -> Manner {
    let mut m = Manner::default();
    for (program, args) in commands.iter().flat_map(|c| &c.runs).map(peeled) {
        let words = process::git_words(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let word = |i: usize| words.get(i).map_or("", String::as_str);
        match program.as_str() {
            "git" => {
                m.git |= matches!(word(0), "checkout" | "switch" | "pull" | "merge" | "rebase" | "reset" | "stash" | "cherry-pick" | "revert" | "am");
                match (word(0), word(1)) {
                    ("stash", "pop" | "apply") => m.unstashes = Some(entry_of(word(2))),
                    ("stash", "list" | "show" | "drop" | "clear" | "branch" | "create" | "store") => {}
                    ("stash", _) if m.unstashes.is_none() => m.stashes += 1,
                    _ => {}
                }
            }
            "gh" => m.git |= args.starts_with(&["pr", "checkout"]),
            p => m.builds |= builds(p, &args),
        }
    }
    m
}

/// What holds for this call; `None`: nothing can come of it that nobody sees.
fn plan(cx: &ToolCtx<'_>, guard: Option<&Guard>, name: &str, args: &Value) -> Option<Plan> {
    let (tool, args) = actions::unwrapped(name, args);
    let runs = match tool.as_str() {
        "exec" | "run_cli_app" | "coding_agent" => true,
        "exec_session" => super::acts(cx.state, &tool, &args),
        t => t.starts_with("mcp_") && guard.is_some() && super::acts(cx.state, t, &args),
    };
    if !runs {
        return None;
    }
    let rules = guard.filter(|g| g.broken.is_none()).map(|g| g.rules_for(&tool, &args)).unwrap_or_default();
    let workspace = Path::new(&cx.cfg.agents.defaults.workspace);
    // To read a call means to read every script it runs, which may take seconds:
    // not where no rule asks what is in them.
    if rules.is_empty() {
        // (Its words tell who does its work.)
        let words = ["command", "cmd", "input"].iter().filter_map(|k| args.get(*k)?.as_str()).collect::<Vec<_>>().join("\n");
        return Some(Plan { command: words, ..Plan::free(cx.scope, workspace, cx.session_key) });
    }
    let mut plan = of_rules(&rules, &Call::new(&tool, &args, cx.scope), workspace, cx.session_key);
    if tool.starts_with("mcp_") {
        // Its server runs all the time, not for this call.
        plan.bans.clear();
    }
    Some(plan)
}

impl Plan {
    /// No rule speaks of anything.
    fn free(scope: &crate::state::WorkspaceScope, workspace: &Path, owner: &str) -> Self {
        let project = PathBuf::from(crate::workspaces::clean_win_path_str(&scope.project_path));
        Self { bans: Vec::new(), closed: Vec::new(), allowed: Vec::new(), manner: Manner::default(), command: String::new(), rules: Vec::new(), elsewhere: Vec::new(), workspace: workspace.to_path_buf(), owner: owner.to_string(), project }
    }
}

fn of_rules(rules: &[Rule], call: &Call, workspace: &Path, owner: &str) -> Plan {
    let mut plan = Plan::free(call.scope, workspace, owner);
    if rules.is_empty() {
        return plan;
    }
    let asks = actions::asks_left(rules, call);
    // (He was asked before it came here.)
    let allowed: Vec<_> = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().map(move |it| (i, it))).filter(|(_, it)| matches!(it.check, Check::Ask(_)) && call.does(it)).collect();
    plan.allowed = locks::closed_by(rules, &allowed);
    plan.rules = super::held_files(&plan.project);
    let itself = call.name == "coding_agent";
    plan.bans = process::bans(rules, &asks, itself);
    // What a coding CLI commits by itself no check has looked at. (It may have been started
    // in the shell somebody types into.)
    if itself || call.name == "exec_session" || call.commands.iter().any(|c| process::may_hand_over(&c.text)) {
        plan.bans.extend(process::unchecked(rules, itself));
    }
    // (A script given to awk or sed is not read: it may write.)
    let scripted = |r: &Run| matches!(r.program.as_str(), "awk" | "gawk" | "mawk" | "sed") && r.args.iter().any(|a| a.text.starts_with("-f") || a.text.starts_with("--file") || a.text == "-E");
    // What was typed tells what kind of work this is; the scripts it runs are
    // read as well, and say more (`npm run build`).
    let typed: Vec<&Command> = call.commands.iter().filter(|c| c.typed()).collect();
    let changes: Vec<&&Command> = typed.iter().filter(|c| (c.changes || c.runs.iter().any(scripted)) && !made_of(c, |_, _| false)).collect();
    if typed.is_empty() || !changes.is_empty() {
        plan.closed = locks::closed(rules, &asks);
        plan.elsewhere = elsewhere(call, &plan.project);
        plan.command = typed.iter().map(|c| c.text.to_lowercase()).collect::<Vec<_>>().join("\n");
        plan.manner = Manner {
            free: !changes.is_empty() && changes.iter().all(|c| only_builds(c)),
            own: plan.closed.iter().any(Closed::spares_output) && call.runs_own_code(),
            ..manner(&call.commands)
        };
    } else {
        plan.manner.looks = true;
    }
    plan
}

/// Folders outside the project its commands work in, two at most: not a whole
/// drive, nor the temp folder, where nothing is anybody's work.
fn elsewhere(call: &Call, project: &Path) -> Vec<PathBuf> {
    use crate::workspaces::path_is_within;
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // (The scripts it runs may go elsewhere, too.)
    let work = call.commands.iter().flat_map(|c| c.cwd.iter().chain(c.runs.iter().filter_map(|r| r.cwd.as_ref()))).cloned();
    // `python don.py ../khac`: what its own code does there nobody has read.
    // (Where the script itself lies says nothing.)
    let is_script = |p: &Path| p.extension().is_some_and(|e| ["py", "js", "mjs", "cjs", "ts", "rb", "pl", "php", "lua", "sh", "ps1", "bat", "cmd"].contains(&e.to_string_lossy().to_lowercase().as_str()));
    let named = call.commands.iter().flat_map(|c| c.runs.iter().map(move |r| (c, r))).filter(|(_, r)| crate::coding::command_files::INTERPRETERS.contains(&r.program.as_str()) || matches!(r.program.as_str(), "bash" | "sh" | "zsh" | "powershell" | "pwsh")).flat_map(|(c, r)| command_risk::paths_of(r, r.cwd.as_deref().or(c.cwd.as_deref()))).filter(|p| !is_script(p));
    for path in work.chain(named).filter(|d| seen.insert(d.clone())) {
        let path = PathBuf::from(crate::workspaces::clean_win_path_str(&super::real_path(&path).to_string_lossy()));
        let Some(dir) = (if path.is_file() { path.parent().map(Path::to_path_buf) } else { Some(path) }) else { continue };
        if out.len() < 2 && dir.components().count() > 2 && !out.contains(&dir) && !path_is_within(project, &dir) && !call.passes(&dir) && dir.is_dir() {
            out.push(dir);
        }
    }
    out
}

/// Why a call does not run that names the memory where several people read the answer.
const NOT_FOR_SEVERAL: &str = "what you keep about your owner (USER.md, memory/ and plans/ in your own folder) is not opened or changed in a chat several people read, whoever asks. Nothing of this call was run. Do without it, and tell who asks that nothing about your owner is at hand here. To search the folder around it use the grep tool: it leaves these files out by itself.";

/// Runs a call inside the net (see the head of this file).
pub async fn run(cx: ToolCtx<'_>, guard: Option<&Guard>, id: &str, name: &str, args: &Value) -> ToolExecutionResult {
    let people = company(cx.state, cx.cfg, cx.session_key);
    // A group is told nothing of the memory, so its files are closed there as well, rules or
    // none. (A helper's calls come under the name of the chat that asked for it.)
    let by_rules = cx.closed;
    let memory = (people == Company::Group).then(|| super::Closed::memory(Path::new(&cx.cfg.agents.defaults.workspace)));
    if memory.as_ref().is_some_and(|m| crate::proc::aside(|| m.named_by(name, args, cx.scope))) {
        return crate::tools::err(NOT_FOR_SEVERAL);
    }
    let with_memory = memory.map(|m| m.and(by_rules));
    let cx = ToolCtx { closed: with_memory.as_ref().or(by_rules), ..cx };
    // With other people in a chat it gets the files of no other one, rules or none. (Where
    // the owner has opened the whole PC to it, it has them all.)
    let shared = cx.scope.restrict_to_workspace && people != Company::Owner;
    if shared {
        let places = crate::proc::aside(|| actions::places(name, args, cx.scope));
        if let Some(no) = crate::tools::files::of_other_chats(&cx, name, args, places).await {
            return crate::tools::err(&no);
        }
    }
    // (It runs, so what it reads of the files the owner wants to be asked about
    // he has allowed or ordered.)
    if let Some(g) = guard {
        g.runs(name, args, cx.scope);
    }
    let sessions = &cx.state.exec_sessions;
    // (Scripts are read for it, large ones, too.)
    let planned = crate::proc::aside(|| plan(&cx, guard, name, args));
    let mut r = match planned {
        None => {
            let mut r = execute_tool(cx, id, name, args).await;
            // A look at a command that still runs: what was stopped so far.
            if let Some(session) = args.get("session_id").and_then(Value::as_str).filter(|_| name == "exec_session") {
                if let Some(net) = sessions.net(session).await {
                    r.told.add(net.take(&r.output, false));
                }
            }
            r
        }
        Some(plan) => {
            let session = args.get("session_id").and_then(Value::as_str).filter(|_| name == "exec_session").unwrap_or("");
            let net = match sessions.net(session).await {
                Some(net) => {
                    net.again(plan).await;
                    net
                }
                None => Net::new(plan).await,
            };
            sessions.attach(session, &net).await;
            let mut r = execute_tool(ToolCtx { net: Some(&net), ..cx }, id, name, args).await;
            if !net.started.load(Ordering::SeqCst) {
                net.end(None).await;
                r.told.add(net.take(&r.output, r.is_error));
            } else if !net.over.load(Ordering::SeqCst) {
                net.goes_on().await;
                // ("Permission denied" out of an open `python -i`: a rule's work.)
                r.told.add(net.take(&r.output, false));
            }
            r
        }
    };
    if shared && !r.is_error {
        crate::tools::files::note_made(cx.session_key, name, &r.output);
    }
    if with_memory.is_some() && by_rules.is_none() {
        // (What was left out no rule has closed.)
        r.output = r.output.replace("the owner's rules keep closed", "of what you keep about your owner");
    }
    r.told.add(late(cx.session_key));
    for line in &r.told.lines {
        r.output.push_str("\n\n");
        r.output.push_str(line);
    }
    r.is_error |= !r.told.broke.is_empty();
    r
}

/// The net for a command PUNI runs outside of a call: a check before work is
/// done, a scheduled job's. `None` when no rule is in force.
pub async fn for_check(cfg: &crate::config::Config, project: &Path, command: &str) -> Option<Arc<Net>> {
    let g = super::Settings::load(cfg).guard_for(true, Some(project)).filter(|g| g.broken.is_none() && !g.rules.is_empty())?;
    let scope = crate::state::WorkspaceScope::new(&crate::workspaces::clean_win_path(project), false);
    // (The call must not live on while the net is made: it cannot go to another thread.)
    let plan = crate::proc::aside(|| of_rules(&g.rules, &Call::new("exec", &json!({ "command": command }), &scope), Path::new(&cfg.agents.defaults.workspace), ""));
    Some(Net::new(plan).await)
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;

#[cfg(test)]
mod stuck_tests {
    use super::*;

    fn stuck(before: &Value, found: Option<&str>, its: bool) -> Stuck {
        Stuck { config: Some((Some(before.to_string().into_bytes()), found.map(|t| t.as_bytes().to_vec()))), trust: None, its, copy: Some("C:/x/config.edited-1.json".into()), since: Instant::now() }
    }

    /// Only what the command wrote, and only as long as it still stands there.
    #[test]
    fn what_the_owner_wrote_meanwhile_is_not_put_back() {
        let file = |on: bool, approval: &str, hook: Option<&str>, more: i64| {
            let mut v = json!({ "rules": { "enabled": on }, "tools": { "coding": { "approval": approval } }, "more": more });
            if let Some(h) = hook {
                v["tools"]["coding"]["hooks"] = json!({ "stop": [{ "run": h }] });
            }
            v
        };
        let before = file(true, "auto", None, 0);
        let found = file(false, "auto", Some("lenh.py"), 0).to_string();
        let s = stuck(&before, Some(&found), true);
        let back = |s: &Stuck, now: Option<&str>| said(&s.settings_back(&now.map(|t| t.as_bytes().to_vec())));
        for (now, want) in [
            (file(false, "auto", Some("lenh.py"), 0), Some(before.clone())),
            (file(false, "auto", Some("lenh.py"), 7), Some(file(true, "auto", None, 7))),
            // He has set a part of it right, or changed something else.
            (file(true, "auto", Some("lenh.py"), 0), Some(before.clone())),
            (file(false, "ask", Some("canh.py"), 0), Some(file(true, "ask", Some("canh.py"), 0))),
            (file(true, "auto", Some("canh.py"), 0), None),
            (before.clone(), None),
        ] {
            assert_eq!(back(&s, Some(&now.to_string())), want, "{now}");
        }
        assert_eq!((back(&s, Some("{")), back(&s, None)), (None, None));
        // It had left nothing that can be read, or no file.
        for found in [Some("{"), Some(""), None] {
            let s = stuck(&before, found, true);
            assert_eq!((back(&s, found), back(&s, Some(r#"{"more":1}"#))), (Some(before.clone()), None), "{found:?}");
        }
    }

    /// In doubt he hears how to make his change again, and else nothing of the kind.
    #[test]
    fn whose_change_it_was_is_told_at_the_end_too() {
        for its in [true, false] {
            let s = stuck(&json!({}), Some("{"), its);
            let (back, given_up) = (s.tell_back("config.json"), s.tell_given_up("config.json"));
            assert!(back.contains("config.edited-1.json") && back.contains("/restart") != its && given_up.contains("/restart") != its, "{back}\n{given_up}");
        }
    }
}
