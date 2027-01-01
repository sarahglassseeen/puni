//! Running the jobs of `cron_jobs`: which are due, what happens to runs that
//! were missed while the PC was off or asleep, the check that comes before the
//! model, and what follows a run that failed or had nothing to tell.

use chrono::Utc;
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, OwnedMutexGuard, Semaphore};

use crate::agent::{deliver_background, InputOrigin, TurnInput};
use crate::automation::{post_assistant_message, report};
use crate::channels::ChannelState;
use crate::config::Config;
use crate::cron_jobs::{compute_next_run, last_slot, load_jobs, period_ms, span, take_damage, update_jobs, when, CronJobItem, CronRunRecord, MAX_RUN_HISTORY};
use crate::db::Mark;
use crate::events::{chat_id_from_key, LOCAL_SESSION_PREFIX};
use crate::model_errors::{ErrorKind, ProviderError};
use crate::state::{AppState, WorkspaceScope};
use crate::tools::{output, shell, shell_env, shell_pick};

const TICK: Duration = Duration::from_secs(15);
/// The network and the chat channels need a moment after the start.
const FIRST_LOOK: Duration = Duration::from_secs(30);
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// From here on a run is told that it is late.
const LATE: i64 = 5 * MINUTE;
/// When a run that failed for a passing reason is tried again.
const RETRY_AFTER: [i64; 3] = [MINUTE, 5 * MINUTE, 15 * MINUTE];
/// After that only a one-time job is, for the day that `due` gives it: it has
/// no next time that would make up for this one.
const KEEP_TRYING: i64 = 15 * MINUTE;
/// A job is paused after this many failed runs in a row …
const MAX_FAILURES: u32 = 5;
/// … which must have lasted this long when the reason is a passing one: being
/// offline for an evening is not the fault of a job that runs every few minutes.
const PATIENCE: i64 = 12 * HOUR;
/// How long a run waits for a busy chat before it is handed to the running turn.
const CHAT_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 600 });
const CHECK_SECONDS: u64 = 60;
/// What is kept and compared of a check's output.
const CHECK_CHARS: usize = 20_000;

/// Runs at the same time: after a night off many may be due at once.
static RUNS: Semaphore = Semaphore::const_new(3);

/// The chats PUNI writes to on its own at the moment, or is about to.
static CHATS: Mutex<Vec<(String, Arc<tokio::sync::Mutex<()>>)>> = Mutex::new(Vec::new());

/// Waits until it is this one's turn to write into a chat, and keeps the others
/// away until the guard is dropped. Two jobs that are due together would share
/// one turn, and a run with nothing to tell takes back all that came since it began.
pub(crate) async fn alone_in(session_key: &str) -> OwnedMutexGuard<()> {
    let lock = {
        let mut chats = CHATS.lock().unwrap_or_else(|e| e.into_inner());
        chats.retain(|(_, lock)| Arc::strong_count(lock) > 1);
        let known = chats.iter().find(|(key, _)| key == session_key).map(|(_, lock)| lock.clone());
        known.unwrap_or_else(|| {
            let lock: Arc<tokio::sync::Mutex<()>> = Arc::default();
            chats.push((session_key.to_string(), lock.clone()));
            lock
        })
    };
    lock.lock_owned().await
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

// ----------------------------------------------------------------- when to run

#[derive(Debug, PartialEq)]
enum Due {
    No,
    /// Run it, for this planned time.
    Run(i64),
    /// It is too late for the run that was planned then.
    Over(i64),
}

/// Runs that were missed count as one, the newest, and only while it makes
/// sense: a one-time job for a day, a daily one until the next is due. A job
/// with an interval has no fixed times, it simply goes on.
fn due(j: &CronJobItem, now: i64) -> Due {
    let Some(next) = j.next_run_at_ms.filter(|t| j.enabled && !j.running && *t <= now) else { return Due::No };
    let mut planned = if j.retries > 0 { j.planned_at_ms.unwrap_or(next) } else { next };
    let most = match j.schedule.kind.as_str() {
        "at" => DAY,
        "cron" => {
            planned = planned.max(last_slot(&j.schedule, now).unwrap_or(planned));
            period_ms(&j.schedule, now).unwrap_or(DAY).clamp(10 * MINUTE, 31 * DAY)
        }
        _ => i64::MAX,
    };
    if now - planned > most { Due::Over(planned) } else { Due::Run(planned) }
}

/// Puts a stored time right that a change of the clock has made wrong. `true`:
/// something was changed.
fn realign(j: &mut CronJobItem, now: i64) -> bool {
    if !j.enabled || j.running {
        return false;
    }
    let (s, stored) = (&j.schedule, j.next_run_at_ms);
    let earlier = |a: Option<i64>, b: Option<i64>| a.into_iter().chain(b).min();
    let next = match s.kind.as_str() {
        // A try is followed by the next one after a quarter of an hour at most.
        _ if j.retries > 0 => earlier(stored, Some(now + KEEP_TRYING)),
        "every" => earlier(stored, compute_next_run(s, now)),
        "cron" => {
            let time = match stored {
                // The time zone is another one: the same run is the nearest time there.
                Some(t) if last_slot(s, t) != Some(t) => {
                    let before = last_slot(s, t).filter(|b| j.last_run_at_ms.is_none_or(|ran| *b > ran));
                    let after = compute_next_run(s, t);
                    match (before, after) {
                        (Some(b), Some(a)) if a - t < t - b => Some(a),
                        _ => before.or(after).or(stored),
                    }
                }
                t => t,
            };
            let ran = j.last_run_at_ms.filter(|ran| *ran > now);
            if time.is_some() && ran.is_none() && j.updated_at_ms <= now {
                time
            } else {
                // The clock was ahead when this was worked out. When it goes back by
                // seconds, as time servers do it, what has just run is not run again.
                earlier(time, compute_next_run(s, ran.filter(|ran| *ran - now < HOUR).unwrap_or(now)))
            }
        }
        _ => stored,
    };
    j.next_run_at_ms = next;
    next != stored
}

/// A job to run. `planned` is `None` when somebody asked for it by hand: such
/// a run leaves the schedule alone.
struct Start {
    job: CronJobItem,
    planned: Option<i64>,
}

/// Takes the jobs that are due, so that none is started twice, and gives up
/// what is too late. The second list: one-time jobs that were missed for good.
fn claim(cfg: &Config, now: i64) -> (Vec<Start>, Vec<(CronJobItem, i64)>) {
    let (mut starts, mut missed) = (Vec::new(), Vec::new());
    if !load_jobs(cfg).iter_mut().any(|j| realign(j, now) || due(j, now) != Due::No) {
        return (starts, missed);
    }
    let saved = update_jobs(cfg, |jobs| {
        for j in jobs.iter_mut() {
            realign(j, now);
            match due(j, now) {
                Due::No => {}
                Due::Over(planned) => {
                    j.last_status = Some("missed".into());
                    j.next_run_at_ms = compute_next_run(&j.schedule, now);
                    if j.next_run_at_ms.is_none() {
                        j.enabled = false;
                        missed.push((j.clone(), planned));
                    }
                    j.retries = 0;
                }
                Due::Run(planned) => {
                    // (`retries` goes on counting when a newer time takes over from a
                    // run that failed: else a job with short intervals never gets
                    // to the end of its tries, and nobody hears that it fails.)
                    j.planned_at_ms = Some(planned);
                    j.running = true;
                    j.last_run_at_ms = Some(now);
                    j.next_run_at_ms = if j.delete_after_run { None } else { compute_next_run(&j.schedule, now) };
                    starts.push(Start { job: j.clone(), planned: Some(planned) });
                }
            }
        }
    });
    // Not saved (a full disk)? Better no run and no word than one at every tick.
    if saved.is_err() {
        return (Vec::new(), Vec::new());
    }
    (starts, missed)
}

/// Jobs that were running when PUNI ended. A one-time job gets a second
/// chance, but not a third: it may be what ended PUNI.
fn recover(jobs: &mut [CronJobItem]) {
    for j in jobs.iter_mut().filter(|j| j.running) {
        j.running = false;
        let again = j.last_status.as_deref() != Some("interrupted");
        j.last_status = Some("interrupted".into());
        if j.delete_after_run && j.next_run_at_ms.is_none() {
            j.enabled = again;
            j.next_run_at_ms = j.planned_at_ms.or(j.schedule.at_ms).filter(|_| again);
        }
    }
}

// ------------------------------------------------------------------- the check

/// What a check command said.
pub(crate) enum Check {
    /// No output, or exit code 1 (with what was printed all the same).
    Nothing(String),
    Said(String),
    /// `passing`: it may work the next time.
    Failed { why: String, passing: bool },
}

/// What is kept of a check's output. A long one loses its middle, and a hash of
/// the whole takes that place: a line more at the end of a log is a change.
fn kept(text: &str) -> String {
    let total = text.chars().count();
    if total <= CHECK_CHARS {
        return text.to_string();
    }
    let part = CHECK_CHARS / 2;
    let head: String = text.chars().take(part).collect();
    let tail: String = text.chars().skip(total - part).collect();
    format!("{head}\n[… {total} characters in all, hash {:016x} …]\n{tail}", crate::tools::file_state::hash(text.as_bytes()))
}

/// Runs a check command, guarded like a command of the model.
pub(crate) async fn run_check(state: &AppState, cfg: &Config, scope: &WorkspaceScope, command: &str) -> Check {
    // (The model asks for this one: it hears what a command of its own would hear.)
    if let Some(why) = shell::outside(command, None, scope, None) {
        return Check::Failed { why, passing: false };
    }
    check_and_tell(state, cfg, scope, command, &mut Vec::new()).await
}

/// ... `told`: what the owner has to hear of it, whatever it says: files his rules
/// keep were changed meanwhile and put back.
async fn check_and_tell(state: &AppState, cfg: &Config, scope: &WorkspaceScope, command: &str, told: &mut Vec<String>) -> Check {
    use crate::exec_sessions::{end_of, ExecSpec, Wait};
    let lasting = |why: String| Check::Failed { why, passing: false };
    if !cfg.tools.exec.enable {
        return lasting(say!("shell commands are switched off in the settings", "lệnh shell đang bị tắt trong Cài đặt"));
    }
    // Until 0.7.2 such a check ran: the owner of the job has to know what to do.
    if let Some(place) = shell::place_outside(command, None, scope, None) {
        return lasting(say!(
            "its check goes to {place}, outside the working folder of its chat, and that chat is \"Restricted\". Open the chat and switch it to \"Full access\" (under the message field), or change the check.",
            "lệnh kiểm tra đụng tới {place}, nằm ngoài thư mục làm việc của cuộc trò chuyện chứa tác vụ này, mà cuộc trò chuyện đó đang ở chế độ \"Giới hạn\". Hãy mở nó và đổi sang \"Toàn quyền\" (dưới ô nhập tin nhắn), hoặc sửa lệnh kiểm tra."
        ));
    }
    if let Some(refused) = shell::guard_command(cfg, scope, command, None, None, false).await {
        return lasting(refused);
    }
    // The owner's rules as they are now, not as they were when the job was made.
    if let Some(refused) = crate::rules::veto_now(cfg, true, "exec", &serde_json::json!({ "command": command }), scope) {
        return lasting(refused);
    }
    let picked = match shell_pick::pick(command, None) {
        Ok(p) => p,
        Err(e) => return lasting(e),
    };
    // What it prints goes to the model: nothing of the files the rules close.
    let project = PathBuf::from(&scope.project_path);
    let closed = crate::rules::Closed::now(cfg, &project);
    let mut env = shell_env::build_env(&cfg.tools.exec);
    if let Some(c) = &closed {
        c.git_env(&project, &mut env);
    }
    let mgr = &state.exec_sessions;
    let spec = ExecSpec {
        command: picked.command,
        shell: picked.kind,
        cwd: PathBuf::from(crate::workspaces::clean_win_path(std::path::Path::new(&scope.project_path))),
        env,
        max_runtime: Some(Duration::from_secs(CHECK_SECONDS)),
        idle_timeout: 0,
        idle_terminate: false,
        keep_stdin: false,
        owner: String::new(),
        net: crate::rules::net::for_check(cfg, std::path::Path::new(&scope.project_path), command).await,
    };
    let poll = match mgr.start(spec).await {
        Ok(id) => mgr.interact(&id, None, false, Wait::UntilExit((CHECK_SECONDS + 5) * 1000)).await,
        Err(e) => Err(e),
    };
    let p = match poll {
        Ok(p) => p,
        Err(why) => return Check::Failed { why, passing: true },
    };
    // What a rule stopped in it stops it the next time, too.
    if let Some(v) = p.told.lines.iter().find(|l| !l.starts_with('(')).or(p.told.lines.first()).filter(|_| !p.told.broke.is_empty()) {
        return lasting(v.clone());
    }
    told.extend_from_slice(&p.told.notices);
    let text = p.output.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
    let text = match closed {
        Some(c) => c.screened(text, vec![project], false).await,
        None => text,
    };
    let text = kept(text.trim());
    match p.exit_code {
        Some(0) if text.is_empty() => Check::Nothing(text),
        Some(0) => Check::Said(text),
        // PowerShell also ends with 1 when a command in it failed.
        Some(1) if !text.contains("FullyQualifiedErrorId") => Check::Nothing(text),
        _ => Check::Failed { why: format!("`{command}`: {}. {}", end_of(&p), output::fit(&text, 600, 0.3)), passing: true },
    }
}

// --------------------------------------------------------------------- the run

#[derive(Debug, PartialEq)]
enum Outcome {
    Told,
    /// The model had nothing worth telling.
    Quiet,
    /// The check found nothing to do: the model was not asked.
    Nothing,
    Cancelled,
    Failed { why: String, passing: bool },
}

/// The chat a job runs in: the one it was made in, else its own.
fn chat_of(j: &CronJobItem) -> String {
    j.session_key.clone().unwrap_or_else(|| format!("{LOCAL_SESSION_PREFIX}cron-{}", j.id))
}

/// A job whose chat was deleted, or was a temporary one, gets a chat with its
/// name in its place: what it says would be stored nowhere.
async fn ensure_chat(state: &AppState, cfg: &Config, j: &CronJobItem) {
    let key = chat_of(j);
    if !key.starts_with(LOCAL_SESSION_PREFIX) || state.temporary_chats.read().await.contains_key(chat_id_from_key(&key)) {
        return;
    }
    let db = state.db.lock().unwrap();
    if !db.session_exists(&key) {
        let _ = db.ensure_session(&key, Some(&WorkspaceScope::from_default(cfg)), None);
        let _ = db.rename_session(&key, &j.name);
    }
}

/// Whether a failure of the model may be gone at the next try: no connection,
/// an overload, a rate limit. A turn reports it as `ProviderError::for_user`
/// puts it; each kind ends its advice in its own words.
fn passing(why: &str) -> bool {
    [ErrorKind::Network, ErrorKind::Timeout, ErrorKind::RateLimited, ErrorKind::Server].into_iter().any(|kind| {
        let text = ProviderError::new(kind, "").for_user("", "");
        text.rsplit(". ").next().is_some_and(|end| why.contains(end))
    })
}

/// What the model is told in a run. (The template may have Windows line ends.)
fn instruction(about: &serde_json::Value) -> String {
    crate::templates::render("agent/cron_reminder.md", about).replace("\r\n", "\n")
}

async fn busy(state: &AppState, chat_id: &str) -> bool {
    state.active_turns.read().await.contains_key(chat_id)
}

/// Takes a run out of its chat again.
async fn take_back(state: &AppState, key: &str, chat_id: &str, mark: &Mark, keep_work: bool) {
    let whole = state.db.lock().unwrap().rewind(key, mark, keep_work, |t| report(t).is_none()).unwrap_or(false);
    // What the run had read is out of the conversation again.
    crate::tools::file_state::context_cut(key);
    if whole {
        state.send_to_chat(chat_id, &json!({ "event": "history_invalidated", "chat_id": chat_id })).await;
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    }
}

/// One run: the check, the turn in the chat, and what became of it. Also
/// returns what the check printed.
async fn attempt(state: &Arc<AppState>, cfg: &Config, s: &Start) -> (Outcome, Option<String>) {
    let job = &s.job;
    let key = chat_of(job);
    let local = key.starts_with(LOCAL_SESSION_PREFIX);
    let chat_id = if local { chat_id_from_key(&key).to_string() } else { key.clone() };
    if let (false, Some((channel, _))) = (local, key.split_once(':')) {
        // Nobody would get the answer.
        if state.channels.status(channel).await.state != ChannelState::Running {
            return (Outcome::Failed { why: say!("{channel} is not connected", "{channel} chưa kết nối"), passing: true }, None);
        }
    }

    let mut printed = None;
    if let Some(command) = &job.check {
        let scope = state.resolve_session_scope(&key, &chat_id).await;
        let mut told = Vec::new();
        let check = check_and_tell(state, cfg, &scope, command, &mut told).await;
        if !told.is_empty() {
            tell(state, cfg, job, &told.join("\n\n")).await;
        }
        let said = match check {
            Check::Failed { why, passing } => return (Outcome::Failed { why, passing }, None),
            Check::Nothing(_) => String::new(),
            Check::Said(t) => t,
        };
        let known = job.check_output.as_ref();
        let nothing = said.is_empty() || (job.only_on_change && known.is_none_or(|k| *k == said));
        printed = Some(said);
        if nothing {
            return (Outcome::Nothing, printed);
        }
    }

    let began = Instant::now();
    let chat = alone_in(&key).await;
    while busy(state, &chat_id).await && began.elapsed() < CHAT_WAIT {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let place = RUNS.acquire().await;
    let alone = !busy(state, &chat_id).await;
    ensure_chat(state, cfg, job).await;

    let now = now_ms();
    // A job that runs every few minutes is never late, and a second try only after hours.
    let slow = period_ms(&job.schedule, now).is_none_or(|p| p >= HOUR);
    let late = s.planned.map(|p| (p, now - p)).filter(|(_, by)| slow && *by > if job.retries > 0 { HOUR } else { LATE });
    // (A reminder that was cut off by the end of PUNI may have been told already.)
    let broke_off = if job.retries > 0 {
        Some(job.last_error.clone().unwrap_or_default())
    } else {
        (job.delete_after_run && job.last_status.as_deref() == Some("interrupted")).then(|| "PUNI was closed".into())
    };
    let prompt = instruction(&json!({
        "name": job.name,
        "message": job.message,
        "now": when(now),
        "late": late.map(|(p, by)| format!("{} late: it was planned for {}", span(by, false), when(p))),
        "broke_off": broke_off,
        "check": job.check,
        "printed": printed.as_ref().map(|t| output::fit(t, 8_000, 0.6)),
        "before": job.check_output.as_ref().filter(|t| job.only_on_change && !t.is_empty()).map(|t| output::fit(t, 3_000, 0.6)),
        "alone": alone,
    }));
    let mut shown = say!("Scheduled task: {}", "Việc theo lịch: {}", job.name);
    if let Some((_, by)) = late {
        let by = span(by, crate::island::ui_vi());
        shown.push_str(&say!(" ({by} late)", " (trễ {by})"));
    }
    let (ended, mut end) = mpsc::unbounded_channel();
    // "Trừ khi tôi yêu cầu": what he said when he had the job made counts, or
    // it would be refused every night, when nobody can be asked.
    let owner = crate::rules::order_of(&job.id);
    let input = TurnInput { ended: Some(ended), owner, ..TurnInput::background(InputOrigin::Cron, format!("{shown}\n\n{}", job.message), prompt) };
    let mark = state.db.lock().unwrap().mark(&key);
    let outcome = match deliver_background(state, &key, input).await {
        // The turn that runs in the chat has it now. Only when that one comes to
        // a good end is the job done; a Stop was not meant for the job.
        None => {
            drop((place, chat));
            match end.recv().await {
                Some(r) if r.outcome == "completed" => Outcome::Told,
                r => {
                    let why = r.and_then(|r| r.failure);
                    Outcome::Failed { why: why.unwrap_or_else(|| say!("the chat was busy, and its work was stopped", "chat đang bận việc khác, và việc đó đã bị dừng")), passing: true }
                }
            }
        }
        Some(r) if r.outcome == "completed" && report(&r.text).is_none() => {
            take_back(state, &key, &chat_id, &mark, false).await;
            Outcome::Quiet
        }
        Some(r) if r.outcome == "completed" => Outcome::Told,
        Some(r) if r.outcome == "cancelled" => Outcome::Cancelled,
        Some(r) => {
            // The user hears of it from `record`, once, not at every try.
            take_back(state, &key, &chat_id, &mark, true).await;
            let why = r.failure.unwrap_or_else(|| say!("the model gave no answer", "model không trả lời"));
            Outcome::Failed { passing: passing(&why), why }
        }
    };
    (outcome, printed)
}

/// The last word about a one-time job.
fn given_up(name: &str, why: &str) -> String {
    say!(
        "“{name}” could not run: {why}\n\nIt is kept under Automations, where you can start it or give it a new time.",
        "“{name}” không chạy được: {why}\n\nTác vụ vẫn được giữ trong trang Tự động hoá, bạn có thể chạy lại hoặc đặt giờ mới."
    )
}

/// What follows a run that failed. Returns what the user should be told.
fn failed(j: &mut CronJobItem, planned: Option<i64>, why: &str, passing: bool, now: i64) -> Option<String> {
    let name = j.name.clone();
    let Some(planned) = planned else { return Some(say!("“{name}” could not run: {why}", "“{name}” không chạy được: {why}")) };
    if passing && j.enabled {
        let wait = RETRY_AFTER.get(j.retries as usize).copied();
        let goes_on = j.delete_after_run && now + KEEP_TRYING - planned <= DAY;
        if let Some(after) = wait.or(goes_on.then_some(KEEP_TRYING)) {
            j.next_run_at_ms = Some(now + after);
            j.retries += 1;
            // It may take hours from here on: the user hears of it, once.
            return (j.retries as usize == RETRY_AFTER.len() + 1).then(|| say!(
                "“{name}” could not run yet: {why}\n\nPUNI tries again every 15 minutes, for a day at most.",
                "“{name}” chưa chạy được: {why}\n\nPUNI sẽ thử lại 15 phút một lần, trong tối đa một ngày."
            ));
        }
    }
    (j.retries, j.planned_at_ms) = (0, None);
    if j.delete_after_run {
        (j.enabled, j.next_run_at_ms) = (false, None);
        return Some(given_up(&name, why));
    }
    j.failures += 1;
    let since = *j.failing_since_ms.get_or_insert(planned);
    if !j.enabled {
        return None;
    }
    j.next_run_at_ms = compute_next_run(&j.schedule, now);
    if j.failures >= MAX_FAILURES && (!passing || now - since >= PATIENCE) {
        (j.enabled, j.next_run_at_ms, j.paused_by_failure) = (false, None, true);
        return Some(say!(
            "“{name}” failed {} times in a row, so it is paused. The last reason: {why}\n\nOnce that is settled, resume it under Automations.",
            "“{name}” lỗi {} lần liên tiếp nên đã được tạm dừng. Lý do gần nhất: {why}\n\nXử lý xong, bạn bấm Tiếp tục trong trang Tự động hoá.",
            j.failures
        ));
    }
    (j.failures == 1).then(|| say!("“{name}” could not run this time: {why}", "“{name}” lần này không chạy được: {why}"))
}

/// Writes down how a run went, and tells the user what they need to know.
async fn record(state: &Arc<AppState>, cfg: &Config, s: &Start, started: i64, (outcome, printed): (Outcome, Option<String>)) {
    let now = now_ms();
    let write = |jobs: &mut Vec<CronJobItem>| {
        let pos = jobs.iter().position(|j| j.id == s.job.id)?;
        let j = &mut jobs[pos];
        j.running = false;
        let (status, error) = match &outcome {
            Outcome::Told => ("ok", None),
            Outcome::Quiet => ("quiet", None),
            Outcome::Nothing => ("nothing", None),
            Outcome::Cancelled => ("cancelled", None),
            Outcome::Failed { why, .. } => ("error", Some(why.clone())),
        };
        j.last_status = Some(status.into());
        j.last_error = error.clone();
        // A check every minute would push everything else out of the history.
        if outcome != Outcome::Nothing {
            j.run_history.push(CronRunRecord { run_at_ms: started, status: status.into(), duration_ms: now - started, error, session_key: Some(chat_of(j)) });
            let excess = j.run_history.len().saturating_sub(MAX_RUN_HISTORY);
            j.run_history.drain(..excess);
        }
        if let Outcome::Failed { why, passing } = &outcome {
            // What the check printed is not kept: the next run has to see it again.
            return failed(j, s.planned, why, *passing, now);
        }
        if j.only_on_change && j.check == s.job.check {
            j.check_output = printed.clone();
        }
        if !j.paused_by_failure {
            j.forget_failures();
        }
        // Done; unless its time is still to come, or it was given a new one meanwhile.
        let over = s.planned.is_some() || j.schedule.at_ms.is_some_and(|t| t <= now);
        if j.delete_after_run && over && j.schedule.at_ms == s.job.schedule.at_ms {
            crate::rules::keep_order(&s.job.id, "", false);
            jobs.remove(pos);
        }
        None
    };
    let notice = loop {
        match update_jobs(cfg, &write) {
            Ok(notice) => break notice,
            // Until it is written down the job counts as running, and would be run again after a restart.
            Err(e) => eprintln!("{}: {e}", s.job.name),
        }
        tokio::time::sleep(TICK).await;
    };
    if let Some(text) = notice {
        tell(state, cfg, &s.job, &text).await;
    }
}

async fn tell(state: &Arc<AppState>, cfg: &Config, job: &CronJobItem, text: &str) {
    let key = chat_of(job);
    let _chat = alone_in(&key).await;
    ensure_chat(state, cfg, job).await;
    post_assistant_message(state, &key, text, "cron").await;
}

/// Tells the user what is wrong with the list itself, in a chat of its own.
async fn tell_about_list(state: &Arc<AppState>, cfg: &Config, text: &str) {
    let list = CronJobItem { id: "list".into(), name: say!("Automations", "Tự động hoá"), ..Default::default() };
    tell(state, cfg, &list, text).await;
}

async fn run(state: Arc<AppState>, s: Start) {
    let cfg = state.config.read().await.clone();
    let started = now_ms();
    let out = attempt(&state, &cfg, &s).await;
    record(&state, &cfg, &s, started, out).await;
}

/// Runs a job now, on request: its schedule stays as it is, unless it waits for
/// its next try, which this is then. Does nothing while the job is running.
pub async fn trigger_job_now(state: Arc<AppState>, job: CronJobItem) {
    let cfg = state.config.read().await.clone();
    let start = update_jobs(&cfg, |jobs| {
        let j = jobs.iter_mut().find(|j| j.id == job.id && !j.running)?;
        let now = now_ms();
        let planned = j.planned_at_ms.filter(|_| j.retries > 0);
        if planned.is_some() {
            j.next_run_at_ms = if j.delete_after_run { None } else { compute_next_run(&j.schedule, now) };
        }
        j.running = true;
        j.last_run_at_ms = Some(now);
        Some(Start { job: j.clone(), planned })
    });
    match start {
        Ok(Some(s)) => run(state, s).await,
        Ok(None) => {}
        Err(why) => tell(&state, &cfg, &job, &say!("“{}” could not run: {why}", "“{}” không chạy được: {why}", job.name)).await,
    }
}

/// Starts everything that is due at `now`. The handles end with the runs, and
/// with the words about what was missed.
pub async fn run_due(state: &Arc<AppState>, now: i64) -> Vec<tokio::task::JoinHandle<()>> {
    let cfg = state.config.read().await.clone();
    let (starts, missed) = claim(&cfg, now);
    let words = missed.into_iter().map(|(job, planned)| {
        let (name, at) = (&job.name, span(now - planned, crate::island::ui_vi()));
        let text = match job.last_error.as_deref().filter(|_| job.retries > 0) {
            Some(why) => given_up(name, why),
            None => say!(
                "“{name}” was not run: PUNI was not on at its time, and that is {at} ago. It is kept under Automations, where you can start it or give it a new time.",
                "“{name}” đã không chạy: PUNI không mở vào giờ đó, và đã qua {at}. Tác vụ vẫn được giữ trong trang Tự động hoá, bạn có thể chạy lại hoặc đặt giờ mới."
            ),
        };
        // (Its chat may be busy: nothing else waits for that.)
        let (state, cfg) = (state.clone(), cfg.clone());
        tokio::spawn(async move { tell(&state, &cfg, &job, &text).await })
    });
    let words: Vec<_> = words.collect();
    starts.into_iter().map(|s| tokio::spawn(run(state.clone(), s))).chain(words).collect()
}

pub fn spawn_cron_loop(state: Arc<AppState>) {
    tokio::spawn(async move {
        let cfg = state.config.read().await.clone();
        let recovered = || update_jobs(&cfg, |jobs| recover(jobs));
        let mut list = recovered();
        tokio::time::sleep(FIRST_LOOK).await;
        let mut told = false;
        loop {
            if list.is_err() {
                list = recovered();
            }
            let mut news = take_damage();
            if let (Err(e), false) = (&list, told) {
                told = true;
                news.push(say!("No scheduled task can run now: {e}", "Hiện chưa tác vụ nào chạy được: {e}"));
            }
            for text in news {
                tell_about_list(&state, &cfg, &text).await;
            }
            if list.is_ok() {
                run_due(&state, now_ms()).await;
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron_jobs::{add_job, CronScheduleSpec};
    use chrono::{Local, TimeZone};

    fn every(ms: i64) -> CronScheduleSpec {
        CronScheduleSpec { kind: "every".into(), every_ms: Some(ms), ..Default::default() }
    }

    fn cron(expr: &str) -> CronScheduleSpec {
        CronScheduleSpec { kind: "cron".into(), expr: Some(expr.into()), ..Default::default() }
    }

    fn job(schedule: CronScheduleSpec, next: i64) -> CronJobItem {
        CronJobItem { id: uuid::Uuid::new_v4().simple().to_string(), name: "Tin sáng".into(), enabled: true, delete_after_run: schedule.kind == "at", schedule, next_run_at_ms: Some(next), ..Default::default() }
    }

    fn local(text: &str) -> i64 {
        crate::cron_jobs::parse_local_datetime(text).unwrap()
    }

    fn config() -> (Config, PathBuf) {
        let root = std::env::temp_dir().join(format!("pb-cron-{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
        std::fs::create_dir_all(&cfg.agents.defaults.workspace).unwrap();
        (cfg, root)
    }

    #[test]
    fn missed_runs_count_once_and_only_while_they_make_sense() {
        // Every day at 9, the PC was off since Monday.
        let daily = job(cron("0 9 * * *"), local("2026-12-14 09:00"));
        assert_eq!(due(&daily, local("2026-12-14 08:59")), Due::No);
        assert_eq!(due(&daily, local("2026-12-14 09:00")), Due::Run(local("2026-12-14 09:00")));
        assert_eq!(due(&daily, local("2026-12-17 14:20")), Due::Run(local("2026-12-17 09:00")), "one run, for the newest time");
        assert_eq!(due(&daily, local("2026-12-18 08:00")), Due::Run(local("2026-12-17 09:00")), "until the next one");
        // On weekdays: Friday's run is not made up for on Sunday evening.
        let work = job(cron("0 9 * * 1-5"), local("2026-12-18 09:00"));
        assert_eq!(due(&work, local("2026-12-18 21:00")), Due::Run(local("2026-12-18 09:00")));
        assert_eq!(due(&work, local("2026-12-20 21:00")), Due::Over(local("2026-12-18 09:00")));
        // Every ten minutes in office hours: not at night.
        let often = job(cron("*/10 8-17 * * *"), local("2026-12-17 17:50"));
        assert_eq!(due(&often, local("2026-12-17 23:00")), Due::Over(local("2026-12-17 17:50")));
        // An interval just goes on; a one-time job waits a day.
        assert!(matches!(due(&job(every(300_000), 1_000), 90 * DAY), Due::Run(_)));
        let once = job(CronScheduleSpec { kind: "at".into(), at_ms: Some(1_000), ..Default::default() }, 1_000);
        assert_eq!(due(&once, 1_000 + DAY), Due::Run(1_000));
        assert_eq!(due(&once, 1_001 + DAY), Due::Over(1_000));
        // Not while it runs, not while it is paused.
        assert_eq!(due(&CronJobItem { running: true, ..once.clone() }, 2_000), Due::No);
        assert_eq!(due(&CronJobItem { enabled: false, ..once }, 2_000), Due::No);
    }

    #[test]
    fn a_job_is_claimed_once_and_a_crash_is_survived() {
        let (cfg, root) = config();
        let now = now_ms();
        add_job(&cfg, "a".into(), "a".into(), every(3_600_000), None, false).unwrap();
        let at = CronScheduleSpec { kind: "at".into(), at_ms: Some(now + HOUR), ..Default::default() };
        add_job(&cfg, "b".into(), "b".into(), at.clone(), None, true).unwrap();
        add_job(&cfg, "c".into(), "c".into(), at, None, true).unwrap();
        assert!(claim(&cfg, now + 10).0.is_empty());
        let later = now + HOUR + 5_000;
        assert_eq!(claim(&cfg, later).0.len(), 3);
        assert!(claim(&cfg, later + 1).0.is_empty(), "they are running");
        // PUNI ended in the middle: the hourly job waits for its next time, the one-time jobs run again, once.
        let again = |cfg: &Config| {
            update_jobs(cfg, |jobs| recover(jobs)).unwrap();
            claim(cfg, later + 20_000).0.into_iter().map(|s| s.job.name).collect::<Vec<_>>()
        };
        assert_eq!(again(&cfg), ["b", "c"]);
        assert!(again(&cfg).is_empty());
        let jobs = load_jobs(&cfg);
        assert_eq!(jobs.iter().map(|j| j.enabled).collect::<Vec<_>>(), [true, false, false], "kept, not lost");
        // Too late altogether: given up, and the user will be told.
        update_jobs(&cfg, |jobs| {
            jobs[1].enabled = true;
            jobs[1].next_run_at_ms = jobs[1].schedule.at_ms;
        })
        .unwrap();
        let (starts, missed) = claim(&cfg, later + 2 * DAY);
        assert_eq!((starts.len(), missed.len()), (1, 1));
        assert!(!load_jobs(&cfg)[1].enabled);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_job_that_cannot_be_marked_is_not_started() {
        let (cfg, root) = config();
        let at = add_job(&cfg, "a".into(), "a".into(), every(60_000), None, false).unwrap().next_run_at_ms.unwrap();
        // A folder in the way of the new file: the list cannot be saved.
        let blocked = root.join("workspace").join("cron").join("jobs.json.tmp");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(claim(&cfg, at).0.is_empty());
        std::fs::remove_dir(&blocked).unwrap();
        assert_eq!(claim(&cfg, at).0.len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failures_are_tried_again_then_the_job_is_paused() {
        let t = local("2026-12-14 09:00");
        let mut j = job(cron("0 9 * * *"), t);
        // A passing reason: after 1, 5 and 15 minutes, and nobody is bothered.
        for wait in RETRY_AFTER {
            assert_eq!(failed(&mut j, Some(t), "x", true, t), None);
            assert_eq!(j.next_run_at_ms, Some(t + wait));
        }
        // Then it counts as one failed run, and the user hears of the first.
        assert!(failed(&mut j, Some(t), "không có mạng", true, t + HOUR).unwrap().contains("không có mạng"));
        assert_eq!((j.failures, j.retries, j.next_run_at_ms), (1, 0, Some(local("2026-12-15 09:00"))));
        // A lasting reason is not tried again; the fifth in a row pauses the job, with one more word.
        for day in 1..4 {
            assert_eq!(failed(&mut j, Some(t + day * DAY), "x", false, t + day * DAY), None);
        }
        assert!(failed(&mut j, Some(t + 4 * DAY), "sai khoá", false, t + 4 * DAY).unwrap().contains("sai khoá"));
        assert!(!j.enabled && j.paused_by_failure && j.next_run_at_ms.is_none());
        // Offline for three hours does not stop a job that runs every five minutes.
        let mut j = job(every(300_000), t);
        for i in 0..30 {
            failed(&mut j, Some(t + i * 6 * MINUTE), "x", true, t + i * 6 * MINUTE);
        }
        assert!(j.enabled && j.failures >= MAX_FAILURES);
        for i in 120..130 {
            failed(&mut j, Some(t + i * 6 * MINUTE), "x", true, t + i * 6 * MINUTE);
        }
        assert!(j.paused_by_failure, "half a day does");
        // A reminder is kept when it failed for good. A run by hand changes nothing.
        let mut j = job(CronScheduleSpec { kind: "at".into(), at_ms: Some(t), ..Default::default() }, t);
        assert!(failed(&mut j, Some(t), "x", false, t).is_some() && !j.enabled);
        let mut j = job(every(300_000), t);
        assert!(failed(&mut j, None, "x", true, t).is_some() && j.enabled && j.failures == 0 && j.next_run_at_ms == Some(t));
    }

    /// Looks at the clock every minute from `from` to `to`; every run fails for a
    /// passing reason. Returns when it ran, and what the user was told.
    fn offline(cfg: &Config, from: i64, to: i64) -> (Vec<i64>, Vec<String>) {
        let (mut ran, mut told) = (Vec::new(), Vec::new());
        for t in (from..=to).step_by(MINUTE as usize) {
            let (starts, missed) = claim(cfg, t);
            assert!(missed.is_empty());
            for s in starts {
                ran.push(t);
                told.extend(update_jobs(cfg, |jobs| {
                    let j = jobs.iter_mut().find(|j| j.id == s.job.id).unwrap();
                    j.running = false;
                    failed(j, s.planned, "không có mạng", true, t)
                })
                .unwrap());
            }
        }
        (ran, told)
    }

    fn config_with(j: CronJobItem) -> (Config, PathBuf) {
        let (cfg, root) = config();
        update_jobs(&cfg, |jobs| jobs.push(j)).unwrap();
        (cfg, root)
    }

    #[test]
    fn a_job_with_short_intervals_does_not_fail_in_silence() {
        for expr in ["*/10 * * * *", "*/20 * * * *", "* * * * *"] {
            let t = local("2026-12-14 09:00");
            let (cfg, root) = config_with(job(cron(expr), t));
            let (_, told) = offline(&cfg, t, t + 2 * HOUR);
            assert!(told.len() == 1 && told[0].contains("không có mạng"), "{expr}: {told:?}");
            let (_, told) = offline(&cfg, t + 2 * HOUR + MINUTE, t + 14 * HOUR);
            assert_eq!(told.len(), 1, "{expr}: {told:?}");
            assert!(load_jobs(&cfg)[0].paused_by_failure, "{expr}");
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn a_reminder_outlasts_a_dead_network() {
        let t = local("2026-12-14 09:00");
        let once = || job(CronScheduleSpec { kind: "at".into(), at_ms: Some(t), ..Default::default() }, t);
        // Offline from 8:55 to 9:40: it runs soon after that, and the user knows why it is late.
        let (cfg, root) = config_with(once());
        let (ran, told) = offline(&cfg, t, t + 40 * MINUTE);
        assert_eq!(ran.iter().map(|r| (r - t) / MINUTE).collect::<Vec<_>>(), [0, 1, 6, 21, 36]);
        assert_eq!(told.len(), 1, "{told:?}");
        let again = claim(&cfg, t + 51 * MINUTE).0;
        assert_eq!((again.len(), again[0].planned), (1, Some(t)));
        let _ = std::fs::remove_dir_all(root);
        // The whole day: given up in the end, not forgotten.
        let (cfg, root) = config_with(once());
        let (ran, told) = offline(&cfg, t, t + 2 * DAY);
        assert!(ran.last().is_some_and(|r| *r > t + DAY - HOUR && *r <= t + DAY));
        assert!(told.len() == 2 && told[1].contains("không có mạng"), "{told:?}");
        assert!(!load_jobs(&cfg)[0].enabled);
        let _ = std::fs::remove_dir_all(root);
        // Off since the last try, and too late now: the reason is the network, not that PUNI was off.
        let (cfg, root) = config_with(CronJobItem { retries: 2, planned_at_ms: Some(t), last_error: Some("không có mạng".into()), ..once() });
        let (starts, missed) = claim(&cfg, t + 3 * DAY);
        assert!(starts.is_empty() && missed[0].0.retries == 2 && missed[0].0.last_error.is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_clock_that_was_wrong_does_not_silence_a_job() {
        let now = local("2026-12-14 12:00");
        let put_right = |mut j: CronJobItem| {
            realign(&mut j, now);
            assert!(!realign(&mut j, now + 15_000), "once");
            j.next_run_at_ms.unwrap()
        };
        // Three days ahead, then set back.
        assert_eq!(put_right(job(every(300_000), now + 3 * DAY)), now + 300_000);
        let daily = CronJobItem { last_run_at_ms: Some(now + 3 * DAY - HOUR), ..job(cron("0 9 * * *"), local("2026-12-18 09:00")) };
        assert_eq!(put_right(daily.clone()), local("2026-12-15 09:00"));
        assert_eq!(put_right(CronJobItem { last_run_at_ms: None, updated_at_ms: now + 2 * DAY, ..daily }), local("2026-12-15 09:00"));
        let retried = CronJobItem { retries: 2, ..job(CronScheduleSpec { kind: "at".into(), at_ms: Some(now), ..Default::default() }, now + 3 * DAY) };
        assert_eq!(put_right(retried), now + KEEP_TRYING);
        // Set back by seconds just after a run: not run twice.
        let ran = CronJobItem { last_run_at_ms: Some(now + 3_000), ..job(cron("0 12 * * *"), local("2026-12-15 12:00")) };
        let mut j = ran.clone();
        assert!(!realign(&mut j, now - 2_000));
        // What is right stays.
        for j in [job(every(300_000), now + 1_000), job(cron("0 9 * * *"), local("2026-12-15 09:00")), job(cron("0 9 * * *"), local("2026-12-14 09:00")), job(CronScheduleSpec { kind: "at".into(), at_ms: Some(now + 9 * DAY), ..Default::default() }, now + 9 * DAY)] {
            assert!(!realign(&mut j.clone(), now), "{:?}", j.schedule);
        }
    }

    #[test]
    fn in_another_time_zone_a_daily_job_runs_once_a_day() {
        let at = |text: &str| chrono::DateTime::parse_from_rfc3339(text).unwrap().timestamp_millis();
        let nine = |tz: &str| CronScheduleSpec { kind: "cron".into(), expr: Some("0 9 * * *".into()), tz: Some(tz.into()), ..Default::default() };
        let moved = |tz: &str, stored: &str, ran: &str, now: &str| {
            let mut j = CronJobItem { last_run_at_ms: Some(at(ran)), ..job(nine(tz), at(stored)) };
            realign(&mut j, at(now));
            (j.next_run_at_ms.unwrap(), due(&j, at(now)) != Due::No)
        };
        // From Vietnam to London: nothing at 2 in the morning, also when the plane lands before 9.
        for now in ["2026-12-16T08:00:00Z", "2026-12-16T15:00:00Z", "2026-12-17T02:00:05Z"] {
            assert_eq!(moved("+00:00", "2026-12-17T09:00:00+07:00", "2026-12-16T09:00:05+07:00", now), (at("2026-12-17T09:00:00Z"), false), "{now}");
        }
        // And back: at 9 there, or as soon as the PC is on that day, and not at 16:00.
        assert_eq!(moved("+07:00", "2026-12-17T09:00:00Z", "2026-12-16T09:00:05Z", "2026-12-16T20:00:00+07:00"), (at("2026-12-17T09:00:00+07:00"), false));
        assert_eq!(moved("+07:00", "2026-12-17T09:00:00Z", "2026-12-16T09:00:05Z", "2026-12-17T12:00:00+07:00"), (at("2026-12-17T09:00:00+07:00"), true));
    }

    #[tokio::test]
    async fn what_is_added_to_a_long_output_is_a_change() {
        let (cfg, root) = config();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let scope = WorkspaceScope::from_default(&cfg);
        let log = root.join("workspace").join("app.log");
        // (Few long lines: PowerShell takes its time for each.)
        let mut lines = (0..200).map(|i| format!("{i:05} dịch vụ vẫn chạy{}", ", vẫn chạy".repeat(20))).collect::<Vec<_>>();
        let mut printed = Vec::new();
        for new in ["", "LỖI: ổ đĩa đầy", ""] {
            if !new.is_empty() {
                lines.push(new.into());
            }
            std::fs::write(&log, lines.join("\r\n")).unwrap();
            let text = match run_check(&state, &cfg, &scope, "Get-Content app.log -Encoding UTF8").await {
                Check::Said(text) => text,
                Check::Nothing(text) => panic!("nothing: {text}"),
                Check::Failed { why, .. } => panic!("failed: {why}"),
            };
            assert!(text.chars().count() < CHECK_CHARS + 200 && text.starts_with("00000 dịch vụ"));
            printed.push(text);
        }
        assert_ne!(printed[0], printed[1]);
        assert!(printed[1].ends_with("LỖI: ổ đĩa đầy"), "the model sees it");
        assert_eq!(printed[1], printed[2]);
        // In the middle too.
        assert_ne!(kept(&format!("{}a{}", "x".repeat(30_000), "y".repeat(30_000))), kept(&format!("{}b{}", "x".repeat(30_000), "y".repeat(30_000))));
        assert_eq!(kept("ngắn"), "ngắn");
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A job that was given to a busy chat is done when the turn that took it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_handed_to_a_busy_chat_is_not_lost() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let cfg = state.config.read().await.clone();
        let key = format!("{LOCAL_SESSION_PREFIX}{chat}");
        let (cancel, _stopped) = tokio::sync::watch::channel(false);
        state.active_turns.write().await.insert(chat.clone(), crate::state::ActiveTurn { turn_id: "t".into(), started_at: 0.0, cancel });
        let now = now_ms();
        let names = ["uống thuốc", "gọi cho mẹ"];
        for name in names {
            add_job(&cfg, name.into(), name.into(), CronScheduleSpec { kind: "at".into(), at_ms: Some(now + MINUTE), ..Default::default() }, Some(key.clone()), true).unwrap();
        }
        let queued = async |n: usize| {
            for _ in 0..600 {
                if state.pending.lock().unwrap().get(&chat).is_some_and(|v| v.len() == n) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the jobs did not reach the chat");
        };
        let end = async |runs: Vec<tokio::task::JoinHandle<()>>| {
            for r in runs {
                r.await.unwrap();
            }
            load_jobs(&cfg)
        };
        // Both wait for the same end, one does not wait for the other. Then Stop: it was meant for the turn.
        let runs = run_due(&state, now + MINUTE).await;
        queued(2).await;
        assert!(load_jobs(&cfg).iter().all(|j| j.running));
        assert!(crate::commands::stop_turn(&state, &chat).await);
        let jobs = end(runs).await;
        assert!(jobs.len() == 2 && jobs.iter().all(|j| j.enabled && j.retries == 1 && j.next_run_at_ms.is_some()), "{jobs:?}");
        // The turn fails after it has read them; then one comes to a good end.
        for (outcome, left) in [("failed", 2), ("completed", 0)] {
            let runs = run_due(&state, now_ms() + 10 * MINUTE).await;
            queued(2).await;
            let taken = state.pending.lock().unwrap().remove(&chat).unwrap();
            for input in taken {
                assert!(!input.model_text.unwrap().contains("NO_REPLY"), "somebody is there");
                input.ended.unwrap().send(crate::agent::TurnResult { outcome: outcome.into(), ..Default::default() }).unwrap();
            }
            assert_eq!(end(runs).await.len(), left, "{outcome}");
        }
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_user_hears_that_the_list_was_damaged() {
        let (cfg, root) = config();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        std::fs::create_dir_all(root.join("workspace").join("cron")).unwrap();
        std::fs::write(root.join("workspace").join("cron").join("jobs.json"), [0u8; 300]).unwrap();
        update_jobs(&cfg, |jobs| recover(jobs)).unwrap();
        for text in take_damage() {
            tell_about_list(&state, &cfg, &text).await;
        }
        let key = format!("{LOCAL_SESSION_PREFIX}cron-list");
        let said = state.db.lock().unwrap().get_messages(&key).unwrap();
        assert!(said.iter().any(|m| m.content.contains(root.to_string_lossy().as_ref())), "{said:?}");
        assert!(state.db.lock().unwrap().title_of(&key).is_some_and(|t| !t.is_empty()));
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn what_passes_is_told_from_what_stays() {
        use ErrorKind::*;
        for (kind, passes) in [(Network, true), (Timeout, true), (RateLimited, true), (Server, true), (Auth, false), (Quota, false), (NoModel, false), (BadRequest, false), (Refused, false), (Overflow, false), (NoApiKey, false)] {
            let mut e = ProviderError::new(kind, "HTTP 500: something");
            e.retry_after = Some(Duration::from_secs(90));
            assert_eq!(passing(&e.for_user("OpenAI", "gpt")), passes, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn checks_run_through_the_guard() {
        let (cfg, root) = config();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let scope = WorkspaceScope::from_default(&cfg);
        let run = |c: &'static str| run_check(&state, &cfg, &scope, c);
        assert!(matches!(run("echo hello").await, Check::Said(t) if t == "hello"));
        assert!(matches!(run("exit 0").await, Check::Nothing(_)));
        assert!(matches!(run("exit 1").await, Check::Nothing(_)));
        assert!(matches!(run("exit 3").await, Check::Failed { passing: true, why } if why.contains("exit code 3")));
        assert!(matches!(run("format c:").await, Check::Failed { passing: false, .. }));
        let mut off = cfg.clone();
        off.tools.exec.enable = false;
        assert!(matches!(run_check(&state, &off, &scope, "echo hi").await, Check::Failed { passing: false, .. }));
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A check that was made before commands were held in the folder.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_owner_hears_in_his_words_that_a_check_goes_elsewhere() {
        let (cfg, root) = config();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let (held, open) = (WorkspaceScope::new(&cfg.agents.defaults.workspace, true), WorkspaceScope::new(&cfg.agents.defaults.workspace, false));
        let look = "Get-ChildItem C:\\Users\\Public -Filter *.pdf | Select-Object Name";
        let Check::Failed { why, passing: false } = check_and_tell(&state, &cfg, &held, look, &mut Vec::new()).await else { panic!() };
        assert!(why.contains(r"C:\Users\Public") && (why.contains("\"Toàn quyền\"") || why.contains("\"Full access\"")) && !why.contains("tell the user"), "{why}");
        // The model that makes such a job is told as the model is.
        assert!(matches!(run_check(&state, &cfg, &held, look).await, Check::Failed { why, passing: false } if why.contains("tell the user")));
        assert!(!matches!(run_check(&state, &cfg, &open, look).await, Check::Failed { .. }));
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_run_is_told_what_it_needs() {
        let mut v = json!({ "name": "Giá vàng", "message": "Báo giá vàng", "now": "Thursday, 2026-12-17 14:20", "late": null, "broke_off": null, "check": null, "printed": null, "before": null, "alone": true });
        let plain = instruction(&v);
        assert!(plain.starts_with("[Scheduled task \"Giá vàng\". It is Thursday, 2026-12-17 14:20.]\n\nBáo giá vàng\n"), "{plain}");
        assert!(plain.contains("NO_REPLY") && !plain.contains(" late") && !plain.contains("broke off") && !plain.contains("check"), "{plain}");
        v["late"] = json!("5 h 20 min late: it was planned for Thursday, 2026-12-17 09:00");
        v["broke_off"] = json!("mất mạng");
        (v["check"], v["printed"], v["before"]) = (json!("type gia.txt"), json!("92"), json!("91"));
        let full = instruction(&v);
        for part in ["This run is 5 h 20 min late", "mất mạng", "`type gia.txt`", "\n92\n", "\n91\n"] {
            assert!(full.contains(part), "{part} in {full}");
        }
        v["alone"] = json!(false);
        assert!(!instruction(&v).contains("NO_REPLY"));
        assert_eq!(Local.timestamp_millis_opt(local("2026-12-17 09:00")).unwrap().format("%A").to_string(), "Thursday");
    }
}
