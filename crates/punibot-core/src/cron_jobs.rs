//! Scheduled jobs (`cron` tool): one-shot (`at`), interval (`every`) and cron
//! expressions: the list, its schedules, and the tool. Running them is
//! `cron_run`. The outcome and duration of a run are kept in its history (last
//! 20 runs).

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::cron_run::{run_check, Check};
use crate::events::LOCAL_SESSION_PREFIX;
use crate::state::{AppState, WorkspaceScope};

pub use crate::cron_run::{run_due, spawn_cron_loop, trigger_job_now};

pub const MAX_RUN_HISTORY: usize = 20;
const MIN_EVERY_MS: i64 = 5_000;
/// Nothing new runs more often than this, and the model may not add more jobs.
const MIN_PERIOD_MS: i64 = 60_000;
const MAX_JOBS: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CronScheduleSpec {
    pub kind: String, // "cron" | "every" | "at"
    pub at_ms: Option<i64>,
    pub every_ms: Option<i64>,
    pub expr: Option<String>,
    pub tz: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronRunRecord {
    pub run_at_ms: i64,
    pub status: String,
    pub duration_ms: i64,
    pub error: Option<String>,
    pub session_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CronJobItem {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub delete_after_run: bool,
    pub schedule: CronScheduleSpec,
    pub message: String,
    pub session_key: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub next_run_at_ms: Option<i64>,
    pub last_run_at_ms: Option<i64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub run_history: Vec<CronRunRecord>,
    /// A shell command that runs first: the model is asked only when it prints something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// … and only when that is not what it printed the last time.
    #[serde(default)]
    pub only_on_change: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_output: Option<String>,
    /// The planned time of the run that is under way or will be tried again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_at_ms: Option<i64>,
    /// How often that run was tried again (`next_run_at_ms` is then the next try).
    #[serde(default)]
    pub retries: u32,
    /// Runs in a row that failed for good, and since when.
    #[serde(default)]
    pub failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_since_ms: Option<i64>,
    /// Paused by PUNI, because it kept failing.
    #[serde(default)]
    pub paused_by_failure: bool,
}

impl CronJobItem {
    /// A one-time job that failed or was missed is on again with its new time.
    fn set_schedule(&mut self, s: CronScheduleSpec) {
        self.delete_after_run = s.kind == "at";
        self.enabled |= self.delete_after_run && s.at_ms != self.schedule.at_ms;
        self.schedule = s;
    }

    /// Starts counting anew: after a good run, a change, or when it is resumed.
    pub(crate) fn forget_failures(&mut self) {
        (self.retries, self.failures, self.planned_at_ms, self.failing_since_ms, self.paused_by_failure) = (0, 0, None, None, false);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CronStoreFile {
    jobs: Vec<CronJobItem>,
}

static STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static DAMAGE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The job list as it lies on the disk.
struct Store {
    jobs: Vec<CronJobItem>,
    path: PathBuf,
    /// Something in the file makes no sense: it is copied before it is replaced.
    damaged: bool,
}

/// Reads the list. `Err`: it is there, but cannot be opened.
fn read_store(cfg: &Config) -> Result<Store, String> {
    let dir = PathBuf::from(&cfg.agents.defaults.workspace).join("cron");
    let own = dir.join("jobs.puni.json");
    let path = if own.exists() { own.clone() } else { dir.join("jobs.json") };
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Store { jobs: Vec::new(), path, damaged: false }),
        Err(e) => return Err(say!("the list of scheduled tasks cannot be opened ({}): {e}", "không mở được danh sách tác vụ ({}): {e}", path.display())),
    };
    let file: Value = serde_json::from_str(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}')).unwrap_or_default();
    let Some(list) = file["jobs"].as_array() else { return Ok(Store { jobs: Vec::new(), path, damaged: true }) };
    // A workspace shared with nanobot: the file is nanobot's and has another
    // shape. Written by PUNI it would cost nanobot its schedule, so PUNI takes
    // the jobs over into a list of its own.
    if path != own && (file.get("version").is_some() || list.iter().any(|j| j.get("payload").is_some())) {
        return Ok(Store { jobs: list.iter().filter_map(|j| from_nanobot(cfg, j)).collect(), path: own, damaged: false });
    }
    let jobs: Vec<CronJobItem> = list.iter().filter_map(|j| serde_json::from_value(j.clone()).ok()).collect();
    Ok(Store { damaged: jobs.len() < list.len(), jobs, path })
}

/// A job as nanobot keeps it. Its own housekeeping (`system_event`) is left out.
fn from_nanobot(cfg: &Config, j: &Value) -> Option<CronJobItem> {
    let (s, payload, state) = (&j["schedule"], &j["payload"], &j["state"]);
    let text = |v: &Value, key: &str| v[key].as_str().filter(|t| !t.is_empty()).map(str::to_string);
    if payload["kind"].as_str().is_some_and(|k| k != "agent_turn") {
        return None;
    }
    let message = text(payload, "message")?;
    let schedule = CronScheduleSpec { kind: text(s, "kind")?, at_ms: s["atMs"].as_i64(), every_ms: s["everyMs"].as_i64().map(|ms| ms.max(MIN_PERIOD_MS)), expr: text(s, "expr"), tz: text(s, "tz") };
    // (PUNI does not know every time zone.) Such a job is shown with the reason.
    let wrong = validate_schedule(&schedule).err();
    let enabled = wrong.is_none() && j["enabled"] != false;
    let once = schedule.kind == "at";
    let chat = text(payload, "sessionKey").or_else(|| Some(format!("{}:{}", text(payload, "channel")?, text(payload, "to")?)));
    let now = Utc::now().timestamp_millis();
    Some(CronJobItem {
        id: text(j, "id")?,
        name: text(j, "name").unwrap_or_else(|| message.chars().take(40).collect()),
        enabled,
        delete_after_run: once,
        message,
        // A chat of a channel PUNI does not have: the job gets a chat of its own.
        session_key: chat.filter(|k| k.starts_with(LOCAL_SESSION_PREFIX) || k.split_once(':').is_some_and(|(c, _)| cfg.channels.contains_key(c))),
        created_at_ms: j["createdAtMs"].as_i64().unwrap_or(now),
        updated_at_ms: j["updatedAtMs"].as_i64().unwrap_or(now),
        // What was missed while nanobot was off is not made up for all at once;
        // a reminder is, or the user hears that it was missed.
        next_run_at_ms: state["nextRunAtMs"].as_i64().or(schedule.at_ms).filter(|t| enabled && (once || *t > now)),
        last_run_at_ms: state["lastRunAtMs"].as_i64(),
        last_status: if wrong.is_some() { Some("error".into()) } else { text(state, "lastStatus") },
        last_error: wrong.or_else(|| text(state, "lastError")),
        schedule,
        ..Default::default()
    })
}

pub fn load_jobs(cfg: &Config) -> Vec<CronJobItem> {
    read_store(cfg).map(|s| s.jobs).unwrap_or_default()
}

fn damage(path: &Path) -> String {
    let dir = path.parent().unwrap_or(path).display();
    say!(
        "The list of scheduled tasks was damaged, maybe because the PC went off while it was being written. Tasks and reminders may be missing: look at Automations and make the missing ones again. The damaged list is kept in {dir} as “jobs.broken-….json”.",
        "Danh sách tác vụ theo lịch bị hỏng, có thể do máy tắt đột ngột lúc đang ghi. Có thể thiếu tác vụ hoặc lời nhắc: bạn mở trang Tự động hoá để xem và tạo lại cái còn thiếu. Bản bị hỏng được giữ trong {dir} với tên “jobs.broken-….json”."
    )
}

/// What is wrong with the list itself, for the user: it cannot be opened, or
/// jobs in it cannot be understood.
pub fn store_trouble(cfg: &Config) -> Option<String> {
    match read_store(cfg) {
        Err(e) => Some(say!("No scheduled task can run now: {e}", "Hiện chưa tác vụ nào chạy được: {e}")),
        Ok(s) => s.damaged.then(|| damage(&s.path)),
    }
}

/// Damaged lists that were replaced, and that the user has not heard of yet.
pub(crate) fn take_damage() -> Vec<String> {
    std::mem::take(&mut *DAMAGE.lock().unwrap_or_else(|e| e.into_inner()))
}

fn save_jobs(path: &Path, jobs: &[CronJobItem]) -> std::io::Result<()> {
    let body = serde_json::to_vec_pretty(&CronStoreFile { jobs: jobs.to_vec() })?;
    let tmp = path.with_extension("json.tmp");
    fs::create_dir_all(path.parent().unwrap_or(path))?;
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&body)?;
    // Else a power cut can leave a list that is only zeros.
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

/// Loads, changes and saves the job list under one lock. `Err`: nothing was
/// changed, and the text says why.
pub fn update_jobs<R>(cfg: &Config, f: impl FnOnce(&mut Vec<CronJobItem>) -> R) -> Result<R, String> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Store { mut jobs, path, damaged } = read_store(cfg)?;
    let failed = |e: std::io::Error| say!("the list of scheduled tasks cannot be saved ({}): {e}", "không lưu được danh sách tác vụ ({}): {e}", path.display());
    let aside = damaged.then(|| path.with_file_name(format!("jobs.broken-{}.json", Local::now().format("%Y%m%d-%H%M%S"))));
    if let Some(aside) = &aside {
        fs::copy(&path, aside).map_err(failed)?;
    }
    let r = f(&mut jobs);
    let mut saved = save_jobs(&path, &jobs);
    for _ in 0..4 {
        if saved.is_ok() {
            break;
        }
        // An antivirus or a backup holds the file for a moment.
        std::thread::sleep(Duration::from_millis(25));
        saved = save_jobs(&path, &jobs);
    }
    if let Some(aside) = aside {
        match saved {
            Ok(()) => DAMAGE.lock().unwrap_or_else(|e| e.into_inner()).push(damage(&path)),
            // It is still in its place: one copy at every try would be too many.
            Err(_) => drop(fs::remove_file(aside)),
        }
    }
    saved.map_err(failed)?;
    Ok(r)
}

/// Time zone of a cron expression. Only the local zone, UTC and fixed offsets
/// are supported (keeps the executable free of the IANA database).
enum Zone {
    Local,
    Fixed(FixedOffset),
}

fn parse_zone(tz: Option<&str>) -> Result<Zone, String> {
    let Some(tz) = tz.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(Zone::Local) };
    let local_name = iana_time_zone::get_timezone().unwrap_or_default();
    if tz.eq_ignore_ascii_case(&local_name) || tz.eq_ignore_ascii_case("local") {
        return Ok(Zone::Local);
    }
    if tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("Etc/UTC") || tz == "Z" {
        return Ok(Zone::Fixed(FixedOffset::east_opt(0).unwrap()));
    }
    let raw = tz.trim_start_matches("UTC").trim_start_matches("GMT");
    if let Some((sign, rest)) = raw.split_at_checked(1) {
        let sign = match sign {
            "+" => 1,
            "-" => -1,
            _ => 0,
        };
        if sign != 0 {
            let (h, m) = rest.split_once(':').unwrap_or((rest, "0"));
            if let (Ok(h), Ok(m)) = (h.parse::<i32>(), m.parse::<i32>()) {
                if let Some(off) = FixedOffset::east_opt(sign * (h * 3600 + m * 60)) {
                    return Ok(Zone::Fixed(off));
                }
            }
        }
    }
    Err(format!("unsupported time zone '{tz}': use the local zone ({local_name}), UTC, or an offset like +07:00"))
}

fn normalize_expr(expr: &str) -> String {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() == 5 {
        // Standard 5-field cron counts weekdays 0-7 (0 and 7 = Sunday); the
        // `cron` crate counts 1-7 from Sunday, so numeric weekdays are mapped.
        format!("0 {} {} {} {} {}", fields[0], fields[1], fields[2], fields[3], unix_dow_to_crate(fields[4]))
    } else {
        expr.to_string()
    }
}

/// Maps a standard cron day-of-week field (0-7, Sunday = 0 or 7) to the
/// `cron` crate's numbering (1-7, Sunday = 1). Names (`MON-FRI`), `*` and `?`
/// are the same in both and stay as they are.
fn unix_dow_to_crate(field: &str) -> String {
    let map = |v: u32| v % 7 + 1;
    let parts: Vec<String> = field
        .split(',')
        .map(|part| {
            let (range, step) = match part.split_once('/') {
                Some((r, s)) => (r, s.parse::<u32>().ok()),
                None => (part, None),
            };
            let bounds = match range.split_once('-') {
                Some((a, b)) => a.parse::<u32>().ok().zip(b.parse::<u32>().ok()),
                None => range.parse::<u32>().ok().map(|a| (a, if step.is_some() { 7 } else { a })),
            };
            match bounds {
                // Numeric: list the days explicitly (a range ending on 7 wraps to Sunday).
                Some((a, b)) if a <= b && b <= 7 => {
                    let step = step.unwrap_or(1).max(1) as usize;
                    let mut days: Vec<u32> = (a..=b).step_by(step).map(map).collect();
                    days.sort_unstable();
                    days.dedup();
                    days.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
                }
                _ => part.to_string(),
            }
        })
        .collect();
    parts.join(",")
}

fn too_often() -> String {
    say!("the shortest interval is 1 minute", "khoảng lặp ngắn nhất là 1 phút")
}

/// Planned times of a cron schedule from `from_ms`, the nearest first.
fn slots(schedule: &CronScheduleSpec, from_ms: i64, back: bool, n: usize) -> Vec<i64> {
    fn walk<Z: TimeZone>(it: impl DoubleEndedIterator<Item = DateTime<Z>>, back: bool, n: usize) -> Vec<i64> {
        let ms = |d: DateTime<Z>| d.timestamp_millis();
        if back { it.rev().take(n).map(ms).collect() } else { it.take(n).map(ms).collect() }
    }
    let expr = schedule.expr.as_deref().unwrap_or("");
    let (Ok(sched), Some(from), Ok(zone)) = (Schedule::from_str(&normalize_expr(expr)), Utc.timestamp_millis_opt(from_ms).single(), parse_zone(schedule.tz.as_deref())) else { return Vec::new() };
    match zone {
        Zone::Local => walk(sched.after(&from.with_timezone(&Local)), back, n),
        Zone::Fixed(off) => walk(sched.after(&from.with_timezone(&off)), back, n),
    }
}

/// The newest planned time of a cron schedule that has passed.
pub(crate) fn last_slot(schedule: &CronScheduleSpec, now_ms: i64) -> Option<i64> {
    slots(schedule, now_ms + 1, true, 2).into_iter().find(|t| *t <= now_ms)
}

/// The shortest time between two runs. `None`: it does not repeat.
pub(crate) fn period_ms(schedule: &CronScheduleSpec, now_ms: i64) -> Option<i64> {
    match schedule.kind.as_str() {
        "every" => schedule.every_ms,
        "cron" => {
            let next = slots(schedule, now_ms, false, 8);
            // (A date with a year in it may come only once.)
            next.windows(2).map(|w| w[1] - w[0]).min().or(next.first().map(|_| i64::MAX))
        }
        _ => None,
    }
}

pub fn validate_schedule(schedule: &CronScheduleSpec) -> Result<(), String> {
    match schedule.kind.as_str() {
        "at" => schedule.at_ms.map(|_| ()).ok_or_else(|| "missing time".to_string()),
        "every" => match schedule.every_ms {
            Some(ms) if ms >= MIN_PERIOD_MS => Ok(()),
            _ => Err(too_often()),
        },
        "cron" => {
            let expr = schedule.expr.as_deref().unwrap_or("");
            Schedule::from_str(&normalize_expr(expr)).map_err(|e| format!("invalid cron expression '{expr}': {e}"))?;
            parse_zone(schedule.tz.as_deref())?;
            match period_ms(schedule, Utc::now().timestamp_millis()) {
                None => Err(say!("this schedule never runs", "lịch này không bao giờ chạy")),
                Some(p) if p < MIN_PERIOD_MS => Err(too_often()),
                _ => Ok(()),
            }
        }
        k => Err(format!("unknown schedule kind '{k}'")),
    }
}

pub fn compute_next_run(schedule: &CronScheduleSpec, now_ms: i64) -> Option<i64> {
    match schedule.kind.as_str() {
        "at" => schedule.at_ms.filter(|&t| t > now_ms),
        "every" => schedule.every_ms.map(|ms| now_ms + ms.max(MIN_EVERY_MS)),
        "cron" => slots(schedule, now_ms, false, 1).first().copied(),
        _ => None,
    }
}

fn fmt_ms(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// "25 min", "3 h 20 min", "2 days".
pub(crate) fn span(ms: i64, vi: bool) -> String {
    let min = (ms + 30_000) / 60_000;
    let (m, h, d) = if vi { ("phút", "giờ", "ngày") } else { ("min", "h", "days") };
    match min {
        ..=119 => format!("{min} {m}"),
        120..=2879 if min % 60 == 0 => format!("{} {h}", min / 60),
        120..=2879 => format!("{} {h} {} {m}", min / 60, min % 60),
        _ => format!("{} {d}", (min + 720) / 1440),
    }
}

/// A time the model can pass on: "Friday, 2026-12-18 09:00".
pub(crate) fn when(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|d| d.format("%A, %Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

pub fn describe_schedule(s: &CronScheduleSpec) -> String {
    match s.kind.as_str() {
        "at" => format!("once at {}", s.at_ms.map(fmt_ms).unwrap_or_default()),
        "every" => match s.every_ms.unwrap_or(0) {
            ms if ms % 60_000 == 0 => format!("every {}", span(ms, false)),
            ms => format!("every {} s", ms / 1000),
        },
        _ => format!("cron `{}`{}", s.expr.as_deref().unwrap_or(""), s.tz.as_deref().map(|t| format!(" ({t})")).unwrap_or_default()),
    }
}

fn new_job(name: String, message: String, schedule: CronScheduleSpec, session_key: Option<String>) -> CronJobItem {
    let now = Utc::now().timestamp_millis();
    CronJobItem {
        id: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
        name,
        enabled: true,
        delete_after_run: schedule.kind == "at",
        next_run_at_ms: compute_next_run(&schedule, now),
        schedule,
        message,
        session_key,
        created_at_ms: now,
        updated_at_ms: now,
        ..Default::default()
    }
}

pub fn add_job(
    cfg: &Config,
    name: String,
    message: String,
    schedule: CronScheduleSpec,
    session_key: Option<String>,
    delete_after_run: bool,
) -> Result<CronJobItem, String> {
    let item = CronJobItem { delete_after_run, ..new_job(name, message, schedule, session_key) };
    update_jobs(cfg, |jobs| jobs.push(item.clone()))?;
    // Typed on the Automations page: the owner's own words.
    crate::rules::keep_order(&item.id, &item.message, false);
    Ok(item)
}

/// Parses an ISO datetime; naive values are local time.
fn parse_at(at: &str) -> Result<i64, String> {
    let at = at.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(at) {
        return Ok(dt.timestamp_millis());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(at, fmt) {
            return Local
                .from_local_datetime(&n)
                .earliest()
                .map(|d| d.timestamp_millis())
                .ok_or_else(|| format!("'{at}' does not exist in the local time zone"));
        }
    }
    Err(format!("invalid ISO datetime '{at}'. Expected YYYY-MM-DDTHH:MM:SS"))
}

fn schedule_from_args(args: &Value) -> Result<Option<CronScheduleSpec>, String> {
    let every = args.get("every_seconds").and_then(Value::as_i64);
    let expr = args.get("cron_expr").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let at = args.get("at").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let minutes = args.get("in_minutes").and_then(Value::as_f64).filter(|m| *m > 0.0 && *m < 5_000_000.0);
    let tz = args.get("tz").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let count = [every.is_some(), expr.is_some(), at.is_some(), minutes.is_some()].iter().filter(|b| **b).count();
    if count == 0 {
        return Ok(None);
    }
    if count > 1 {
        return Err("use exactly one of in_minutes, at, cron_expr and every_seconds".into());
    }
    if tz.is_some() && expr.is_none() {
        return Err("tz can only be used with cron_expr".into());
    }
    let spec = if let Some(secs) = every {
        CronScheduleSpec { kind: "every".into(), every_ms: Some(secs.saturating_mul(1000)), ..Default::default() }
    } else if let Some(expr) = expr {
        CronScheduleSpec { kind: "cron".into(), expr: Some(expr.trim().to_string()), tz: tz.map(ToString::to_string), ..Default::default() }
    } else if let Some(m) = minutes {
        CronScheduleSpec { kind: "at".into(), at_ms: Some(Utc::now().timestamp_millis() + (m * 60_000.0) as i64), ..Default::default() }
    } else {
        let at_ms = parse_at(at.unwrap_or(""))?;
        if at_ms <= Utc::now().timestamp_millis() {
            return Err(format!("'{}' is not in the future: it is {} now", at.unwrap_or(""), when(Utc::now().timestamp_millis())));
        }
        CronScheduleSpec { kind: "at".into(), at_ms: Some(at_ms), ..Default::default() }
    };
    validate_schedule(&spec)?;
    Ok(Some(spec))
}

/// A job in words: what, when, how it went.
fn job_line(j: &CronJobItem) -> String {
    let now = Utc::now().timestamp_millis();
    let mut out = format!("- {} `{}`: {}", j.name, j.id, describe_schedule(&j.schedule));
    match j.next_run_at_ms.filter(|_| j.enabled) {
        Some(t) if j.retries > 0 => out.push_str(&format!("; the last run failed and is tried again at {}", when(t))),
        Some(t) => out.push_str(&format!("; next run {} (in {}; time zone {})", when(t), span((t - now).max(0), false), local_zone_name())),
        None if j.paused_by_failure => out.push_str(&format!("; paused by PUNI after {} failed runs in a row", j.failures)),
        None => out.push_str("; paused"),
    }
    if j.running {
        out.push_str("; running now");
    }
    if let (Some(st), Some(t)) = (&j.last_status, j.last_run_at_ms) {
        out.push_str(&format!("; last run {}: {st}{}", fmt_ms(t), j.last_error.as_deref().map(|e| format!(" ({})", short(e, 300))).unwrap_or_default()));
    }
    if let Some(c) = &j.check {
        out.push_str(&format!("; first runs `{c}`{}", if j.only_on_change { ", and goes on only when its output has changed" } else { "" }));
    }
    format!("{out}\n  task: {}", short(&j.message, 300))
}

fn short(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= most { text } else { text.chars().take(most).collect::<String>() + "…" }
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn action_of(args: &Value) -> &str {
    match args.get("action").and_then(Value::as_str).unwrap_or("list") {
        "create" => "add",
        "delete" => "remove",
        "edit" | "change" => "update",
        "disable" => "pause",
        "enable" => "resume",
        a => a,
    }
}

/// The same task at the same times.
fn twins(a: &CronJobItem, b: &CronJobItem) -> bool {
    let text = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let (x, y) = (&a.schedule, &b.schedule);
    text(&a.message) == text(&b.message)
        && x.kind == y.kind
        && x.every_ms == y.every_ms
        && x.at_ms.unwrap_or(0).abs_diff(y.at_ms.unwrap_or(0)) < 60_000
        && x.expr.as_deref().map(text) == y.expr.as_deref().map(text)
        && x.tz == y.tz
}

pub const TOOL_DESCRIPTION: &str = "Reminders and tasks for later. When the time comes, you get `message` as your instruction in this chat, with nobody watching, and your answer is delivered here. \
add takes message and one schedule: in_minutes (once; use it for \"in 20 minutes\" instead of working out the time), at (once), cron_expr (calendar times: daily, on weekdays, monthly) or every_seconds (an interval). \
Write the message so that it can be carried out without this conversation: what to do, with which files, links and numbers, how to report, and when to say nothing; leave the time out of it. \
For \"tell me when X changes\" add check, a shell command that prints the state: you are only asked when it prints something, or, with only_on_change, when that differs from the last time. Nothing is spent while all is quiet. \
List the jobs before you change or remove one; change a job instead of adding a second one like it. Tell the user when it runs next, in words, as the result says.";

pub fn tool_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["add", "list", "update", "pause", "resume", "run", "remove", "history"], "description": "run starts a job now, besides its schedule. update changes only the fields you give." },
            "job_id": { "type": "string", "description": "For everything but add and list." },
            "name": { "type": "string", "description": "A short title in the user's language." },
            "message": { "type": "string", "description": "For add: the instruction for each run." },
            "in_minutes": { "type": "number", "description": "Once, this many minutes from now." },
            "at": { "type": "string", "description": "Once, at this local time: 2026-02-12T10:30." },
            "cron_expr": { "type": "string", "description": "Five fields: minute hour day month weekday, e.g. '30 8 * * MON-FRI' (local time unless tz is given)." },
            "tz": { "type": "string", "description": "For cron_expr, when the user names another time zone: UTC, or an offset such as +09:00." },
            "every_seconds": { "type": "integer", "minimum": 60, "description": "Again and again, with this many seconds between two runs." },
            "check": { "type": "string", "description": "A read-only shell command that runs before you are asked. No output or exit code 1: nothing to do. Its output must be the same as long as nothing has changed, so no times of day in it. An empty text takes the check away." },
            "only_on_change": { "type": "boolean", "description": "Ask you only when the output of check is not the same as the last time." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 20, "description": "Runs to show for history (default 5)." }
        },
        "required": ["action"]
    })
}

/// The `cron` tool as a chat calls it: a new check is tried first, and jobs can be started.
pub async fn chat_tool(state: &Arc<AppState>, cfg: &Config, scope: &WorkspaceScope, args: &Value, session_key: Option<&str>) -> Result<String, String> {
    // What a hidden session says is read by nobody: such a job gets a chat of its own.
    let session_key = session_key.filter(|k| !k.starts_with("system:"));
    match action_of(args) {
        "run" => {
            let id = text_arg(args, "job_id").unwrap_or("");
            let job = load_jobs(cfg).into_iter().find(|j| j.id == id).ok_or_else(|| not_found(id))?;
            if job.running {
                return Err(format!("{} is running already", job.name));
            }
            let here = job.session_key.is_some() && job.session_key.as_deref() == session_key;
            let out = format!("Started {}. {}", job.name, if here { "It runs in this chat as soon as your turn is over, so end it now and do not wait." } else { "Its answer goes to its own chat." });
            tokio::spawn(trigger_job_now(state.clone(), job));
            Ok(out)
        }
        "add" | "update" => {
            let Some(command) = text_arg(args, "check") else { return tool(cfg, args, session_key) };
            let (text, said) = match run_check(state, cfg, scope, command).await {
                Check::Failed { why, .. } => return Err(format!("nothing was saved, because the check does not work: {why}")),
                Check::Said(t) => (format!("It printed:\n{}", short(&t, 600)), t),
                Check::Nothing(t) if t.is_empty() => ("It printed nothing: nothing to do now.".into(), t),
                Check::Nothing(t) => (format!("It ended with exit code 1, which means nothing to do, and printed:\n{}", short(&t, 600)), String::new()),
            };
            Ok(format!("{}\nThe check was tried once. {text}", tool_with(cfg, args, session_key, Some(said))?))
        }
        _ => tool(cfg, args, session_key),
    }
}

fn not_found(id: &str) -> String {
    if id.is_empty() { "job_id is missing: take it from action=list".into() } else { format!("there is no job {id}: see action=list") }
}

/// The `cron` tool without what needs the running app. `session_key` binds new
/// jobs to the chat that created them.
pub fn tool(cfg: &Config, args: &Value, session_key: Option<&str>) -> Result<String, String> {
    tool_with(cfg, args, session_key, None)
}

/// `seen`: what the job's check prints now.
fn tool_with(cfg: &Config, args: &Value, session_key: Option<&str>, seen: Option<String>) -> Result<String, String> {
    let action = action_of(args);
    let job_id = text_arg(args, "job_id").unwrap_or("");
    let on_change = args.get("only_on_change").and_then(Value::as_bool);
    let now = Utc::now().timestamp_millis();
    let owner = session_key.map(crate::agent::owner_said).unwrap_or_default();
    match action {
        "list" => {
            let jobs: Vec<String> = read_store(cfg)?.jobs.iter().map(job_line).collect();
            Ok(if jobs.is_empty() { "No scheduled jobs.".into() } else { jobs.join("\n") })
        }
        "add" => {
            let message = text_arg(args, "message").ok_or("'message' is required for add")?.to_string();
            let schedule = schedule_from_args(args)?.ok_or("add needs one of in_minutes, at, cron_expr and every_seconds")?;
            let name = text_arg(args, "name").map(ToString::to_string).unwrap_or_else(|| message.chars().take(40).collect());
            let mut item = new_job(name, message, schedule, session_key.filter(|k| !k.is_empty()).map(ToString::to_string));
            item.check = text_arg(args, "check").map(ToString::to_string);
            item.only_on_change = on_change.unwrap_or(false);
            if item.only_on_change && item.check.is_none() {
                return Err("only_on_change needs check, the command whose output is compared".into());
            }
            item.check_output = seen.filter(|_| item.only_on_change);
            update_jobs(cfg, |jobs| {
                if let Some(j) = jobs.iter().find(|j| twins(j, &item)) {
                    return Err(format!("job `{}` has the same task and the same schedule already:\n{}\nUse update or resume on it instead of adding another.", j.id, job_line(j)));
                }
                if jobs.len() >= MAX_JOBS {
                    return Err(format!("there are {MAX_JOBS} jobs already, and more are not allowed. Ask the user which ones can go."));
                }
                jobs.push(item.clone());
                // The message is the model's; what the owner said to have the
                // job made is kept beside it, where no chat can write.
                crate::rules::keep_order(&item.id, &owner, false);
                Ok(format!("Created job `{}`.\n{}", item.id, job_line(&item)))
            })?
        }
        "remove" | "resume" | "pause" | "update" | "history" => {
            let new_schedule = if action == "update" { schedule_from_args(args)? } else { None };
            update_jobs(cfg, |jobs| {
                let pos = jobs.iter().position(|j| j.id == job_id).ok_or_else(|| not_found(job_id))?;
                let j = &mut jobs[pos];
                match action {
                    "remove" => {
                        let j = jobs.remove(pos);
                        crate::rules::keep_order(&j.id, "", false);
                        return Ok(format!("Removed job {} ({}).", j.name, j.id));
                    }
                    "history" => {
                        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5).clamp(1, MAX_RUN_HISTORY as u64) as usize;
                        let lines: Vec<String> = j
                            .run_history
                            .iter()
                            .rev()
                            .take(limit)
                            .map(|r| {
                                format!(
                                    "- {}: {} in {:.1} s{}",
                                    fmt_ms(r.run_at_ms),
                                    r.status,
                                    r.duration_ms as f64 / 1000.0,
                                    r.error.as_deref().map(|e| format!(" — {e}")).unwrap_or_default()
                                )
                            })
                            .collect();
                        return Ok(if lines.is_empty() { format!("Job {} has not run yet.", j.name) } else { lines.join("\n") });
                    }
                    "resume" => switch(j, true, now)?,
                    "pause" => switch(j, false, now)?,
                    _ => {
                        if let Some(n) = text_arg(args, "name") {
                            j.name = n.to_string();
                        }
                        if let Some(m) = text_arg(args, "message") {
                            if j.message != m {
                                crate::rules::keep_order(&j.id, &owner, true);
                            }
                            j.message = m.to_string();
                        }
                        if args.get("check").is_some_and(Value::is_string) {
                            j.check = text_arg(args, "check").map(ToString::to_string);
                            j.check_output = seen;
                        }
                        j.only_on_change = on_change.unwrap_or(j.only_on_change) && j.check.is_some();
                        if let Some(s) = new_schedule {
                            j.set_schedule(s);
                            j.next_run_at_ms = if j.enabled { compute_next_run(&j.schedule, now) } else { None };
                        }
                        if !j.paused_by_failure {
                            j.forget_failures();
                        }
                        j.updated_at_ms = now;
                    }
                }
                Ok(job_line(j))
            })?
        }
        _ => Err(format!("unknown cron action '{action}'")),
    }
}

/// Pauses or resumes a job.
fn switch(j: &mut CronJobItem, on: bool, now: i64) -> Result<(), String> {
    let next = if on { compute_next_run(&j.schedule, now) } else { None };
    if on && next.is_none() {
        return Err(say!("its time has passed: give it a new one", "đã qua giờ chạy: hãy đặt giờ mới"));
    }
    (j.enabled, j.next_run_at_ms, j.updated_at_ms) = (on, next, now);
    j.forget_failures();
    Ok(())
}

// ------------------------------------------------------------ GUI helpers

/// Name of the local time zone (IANA), e.g. `Asia/Ho_Chi_Minh`.
pub fn local_zone_name() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "local".into())
}

/// Parses a date-time typed by the user: ISO/RFC 3339, or `YYYY-MM-DD HH:MM`
/// in local time.
pub fn parse_local_datetime(text: &str) -> Result<i64, String> {
    parse_at(text)
}

/// Changes a job's name, message, schedule and chat. A one-shot (`at`) job is
/// removed after it runs, like jobs made with the `cron` tool.
pub fn update_job(
    cfg: &Config,
    id: &str,
    name: String,
    message: String,
    schedule: CronScheduleSpec,
    session_key: Option<String>,
) -> Result<CronJobItem, String> {
    validate_schedule(&schedule)?;
    let now = Utc::now().timestamp_millis();
    update_jobs(cfg, |jobs| {
        let j = jobs.iter_mut().find(|j| j.id == id).ok_or_else(|| format!("job {id} not found"))?;
        j.name = name;
        // His own words when he wrote them, and for a job nobody's words are
        // known of (an old one, one made in a chat channel): he has read them
        // and pressed Save.
        if j.message != message || crate::rules::order_of(&j.id).is_empty() {
            crate::rules::keep_order(&j.id, &message, false);
        }
        j.message = message;
        j.set_schedule(schedule);
        j.session_key = session_key;
        j.forget_failures();
        j.updated_at_ms = now;
        j.next_run_at_ms = if j.enabled { compute_next_run(&j.schedule, now) } else { None };
        Ok(j.clone())
    })?
}

/// Pauses or resumes a job.
pub fn set_job_enabled(cfg: &Config, id: &str, enabled: bool) -> Result<(), String> {
    let now = Utc::now().timestamp_millis();
    update_jobs(cfg, |jobs| {
        let j = jobs.iter_mut().find(|j| j.id == id).ok_or_else(|| format!("job {id} not found"))?;
        switch(j, enabled, now)
    })?
}

/// Deletes a job. Returns false when it did not exist.
pub fn remove_job(cfg: &Config, id: &str) -> Result<bool, String> {
    update_jobs(cfg, |jobs| {
        let before = jobs.len();
        jobs.retain(|j| j.id != id);
        crate::rules::keep_order(id, "", false);
        jobs.len() != before
    })
}

/// Runs of a schedule planned in `[from_ms, to_ms)`, for the calendar.
#[derive(Debug, Clone, Default)]
pub struct PlannedRuns {
    /// Run times, at most `per_day_cap` per local day.
    pub times: Vec<i64>,
    /// Local days that have more runs than `per_day_cap`.
    pub more_on: Vec<chrono::NaiveDate>,
}

fn local_day(ms: i64) -> Option<chrono::NaiveDate> {
    Local.timestamp_millis_opt(ms).single().map(|d| d.date_naive())
}

fn local_midnight_ms(day: chrono::NaiveDate) -> Option<i64> {
    Local.from_local_datetime(&day.and_hms_opt(0, 0, 0)?).earliest().map(|d| d.timestamp_millis())
}

/// Lists the runs a schedule will make in `[from_ms, to_ms)`. `next_run_ms`
/// is the job's stored next run: interval jobs step from it. Once a local day
/// holds `per_day_cap` runs the rest of that day is skipped.
pub fn planned_runs(schedule: &CronScheduleSpec, next_run_ms: Option<i64>, from_ms: i64, to_ms: i64, per_day_cap: usize) -> PlannedRuns {
    let mut out = PlannedRuns::default();
    let cap = per_day_cap.max(1);
    // Next candidate after `t` (inclusive), and the first one on the next day.
    let next_from: Box<dyn Fn(i64) -> Option<i64>> = match schedule.kind.as_str() {
        "at" => {
            if let Some(t) = schedule.at_ms.filter(|t| *t >= from_ms && *t < to_ms) {
                out.times.push(t);
            }
            return out;
        }
        "every" => {
            let Some(step) = schedule.every_ms.map(|ms| ms.max(MIN_EVERY_MS)) else { return out };
            let anchor = next_run_ms.unwrap_or(from_ms);
            Box::new(move |t: i64| {
                let k = if t <= anchor { 0 } else { (t - anchor + step - 1) / step };
                Some(anchor + k * step)
            })
        }
        "cron" => {
            let s = schedule.clone();
            Box::new(move |t: i64| compute_next_run(&s, t - 1))
        }
        _ => return out,
    };
    let mut t = next_from(from_ms);
    let mut day: Option<chrono::NaiveDate> = None;
    let mut count = 0usize;
    // Hard limit on steps (a month of days times the cap is far below this).
    for _ in 0..20_000 {
        let Some(at) = t.filter(|at| *at < to_ms) else { break };
        let d = local_day(at);
        if d != day {
            day = d;
            count = 0;
        }
        if count >= cap {
            // Day is full: note it and jump to the next local midnight.
            if let Some(d) = d {
                out.more_on.push(d);
                let Some(next_day) = d.succ_opt().and_then(local_midnight_ms) else { break };
                t = next_from(next_day);
                continue;
            }
            break;
        }
        out.times.push(at);
        count += 1;
        t = next_from(at + 1);
    }
    out
}

/// A job proposed by the model from a description; the user reviews it
/// before it is saved with [`add_job`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDraft {
    pub name: String,
    pub message: String,
    pub schedule: CronScheduleSpec,
}

const DRAFT_SYSTEM: &str = r#"You turn a user's description of a task into a scheduled job for punibot, a desktop AI assistant. At each run punibot receives the job's message as an instruction and answers in a chat.

Reply with one JSON object only (no prose, no code fences):
{"name": "<short title, at most 60 characters, in the user's language>",
 "message": "<the instruction punibot receives at each run, written as a request to punibot, in the user's language; keep every detail the user gave>",
 "schedule": ONE OF
   {"kind": "cron", "expr": "<5 fields: minute hour day-of-month month day-of-week>", "tz": null}
   {"kind": "every", "every_seconds": <integer, at least 60>}
   {"kind": "at", "at": "<YYYY-MM-DDTHH:MM:SS in local time>"}}

Rules:
- Calendar patterns (daily, weekdays, weekly, monthly) use cron. Write days of the week as names: MON TUE WED THU FRI SAT SUN, e.g. "30 8 * * MON-FRI" for every weekday at 8:30.
- Plain intervals ("every 2 hours") use every.
- One-time tasks use at. Resolve relative dates ("tomorrow", "in 20 minutes", "next Monday") from the current local time given below; the time must be in the future.
- Times are local. Only when the user names another time zone, set "tz" to its UTC offset such as "+09:00" (cron only).
- When a daily or weekly task has no time of day, use 09:00.
- When the text cannot be scheduled, reply {"error": "<short reason in the user's language>"}."#;

fn draft_user_prompt(text: &str, now: DateTime<Local>) -> String {
    format!(
        "Current local time: {} ({}), time zone {} (UTC{}).\n\nDescription:\n{}",
        now.format("%Y-%m-%d %H:%M"),
        now.format("%A"),
        local_zone_name(),
        now.format("%:z"),
        text.trim()
    )
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().filter_map(|k| v.get(*k).and_then(Value::as_str)).map(str::trim).find(|s| !s.is_empty())
}

/// Parses and checks the model's JSON reply (code fences and text around the
/// object are tolerated). `now_ms` is used to reject one-shot times in the past.
pub fn parse_draft(raw: &str, now_ms: i64) -> Result<JobDraft, String> {
    let start = raw.find('{').ok_or("the model did not return JSON")?;
    let end = raw.rfind('}').filter(|e| *e > start).ok_or("the model did not return JSON")?;
    let v: Value = serde_json::from_str(&raw[start..=end]).map_err(|e| format!("the model returned invalid JSON: {e}"))?;
    let sched = v.get("schedule").filter(|s| s.is_object()).unwrap_or(&v);
    if let Some(err) = str_field(&v, &["error"]) {
        if v.get("schedule").is_none() {
            return Err(err.to_string());
        }
    }
    let message = str_field(&v, &["message", "prompt", "task"]).ok_or("the draft has no message")?.to_string();
    let name: String = str_field(&v, &["name", "title"]).unwrap_or(&message).chars().take(80).collect();

    let expr = str_field(sched, &["expr", "cron_expr", "cron"]);
    let every = ["every_seconds", "seconds"].iter().find_map(|k| sched.get(*k).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f.round() as i64))));
    let at = str_field(sched, &["at", "at_time", "datetime"]);
    let kind = match str_field(sched, &["kind", "type"]).map(str::to_lowercase) {
        Some(k) => k,
        None if expr.is_some() => "cron".into(),
        None if every.is_some() => "every".into(),
        None if at.is_some() => "at".into(),
        None => return Err("the draft has no schedule".into()),
    };
    let schedule = match kind.as_str() {
        "cron" => {
            let tz = str_field(sched, &["tz", "timezone"]).filter(|t| !t.eq_ignore_ascii_case("null") && !t.eq_ignore_ascii_case("local"));
            CronScheduleSpec { kind: "cron".into(), expr: Some(expr.ok_or("the draft has no cron expression")?.to_string()), tz: tz.map(str::to_string), ..Default::default() }
        }
        "every" => {
            let secs = every.filter(|s| *s > 0).ok_or("the draft has no interval")?;
            CronScheduleSpec { kind: "every".into(), every_ms: Some(secs.saturating_mul(1000)), ..Default::default() }
        }
        "at" => {
            let at_ms = parse_at(at.ok_or("the draft has no run time")?)?;
            if at_ms <= now_ms {
                return Err(format!("{} is in the past", fmt_ms(at_ms)));
            }
            CronScheduleSpec { kind: "at".into(), at_ms: Some(at_ms), ..Default::default() }
        }
        k => return Err(format!("unknown schedule kind '{k}'")),
    };
    validate_schedule(&schedule)?;
    if compute_next_run(&schedule, now_ms).is_none() {
        return Err("this schedule never runs".into());
    }
    Ok(JobDraft { name, message, schedule })
}

/// Asks the model to turn a description ("every weekday at 8:30 remind me to
/// check email") into a job draft. Nothing is saved.
pub async fn draft_from_description(state: &Arc<AppState>, text: &str) -> Result<JobDraft, String> {
    if text.trim().is_empty() {
        return Err("describe the task first".into());
    }
    let cfg = state.config.read().await.clone();
    let mut chain = crate::runner::model_chain(&cfg, None);
    for rt in &mut chain {
        rt.temperature = 0.0;
        rt.max_tokens = rt.max_tokens.min(4096);
    }
    let messages = [json!({ "role": "user", "content": draft_user_prompt(text, Local::now()) })];
    // Streamed chunks are not shown anywhere; drain them.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::providers::StreamChunk>();
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(false);
    let res = crate::runner::call_with_recovery(&state.http, &state.model_health, &chain, "standard", DRAFT_SYSTEM, &messages, &[], &[], tx, cancel_rx).await;
    let _ = drain.await;
    let (resp, _) = res.map_err(|e| e.to_string())?;
    parse_draft(&resp.content, Utc::now().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_parse_and_compute() {
        let s = schedule_from_args(&json!({ "cron_expr": "0 9 * * *" })).unwrap().unwrap();
        let next = compute_next_run(&s, Utc::now().timestamp_millis()).unwrap();
        assert!(next > Utc::now().timestamp_millis());
        let local = Local.timestamp_millis_opt(next).unwrap();
        assert_eq!(local.format("%H:%M").to_string(), "09:00");

        let s = schedule_from_args(&json!({ "cron_expr": "30 8 * * *", "tz": "+00:00" })).unwrap().unwrap();
        let next = compute_next_run(&s, Utc::now().timestamp_millis()).unwrap();
        assert_eq!(Utc.timestamp_millis_opt(next).unwrap().format("%H:%M").to_string(), "08:30");

        assert!(schedule_from_args(&json!({ "every_seconds": 60, "cron_expr": "* * * * *" })).is_err());
        assert!(schedule_from_args(&json!({ "at": "2000-01-01T00:00:00" })).is_err());
        assert!(schedule_from_args(&json!({ "cron_expr": "0 9 * * *", "tz": "Mars/Base" })).is_err());
        let at = schedule_from_args(&json!({ "at": "2999-01-01T10:30" })).unwrap().unwrap();
        assert_eq!(at.kind, "at");
    }

    #[test]
    fn cron_tool_checks_answers_and_refuses() {
        let root = std::env::temp_dir().join(format!("pb-crontool-{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.to_string_lossy().to_string();
        let run = |args: Value| tool(&cfg, &args, Some("websocket:a"));
        let out = run(json!({ "action": "add", "name": "Email", "message": "Check the mail", "cron_expr": "30 8 * * 1-5" })).unwrap();
        let next = load_jobs(&cfg)[0].next_run_at_ms.unwrap();
        assert!(out.contains(&when(next)) && out.contains(&local_zone_name()), "{out}");
        let id = load_jobs(&cfg)[0].id.clone();
        // The same once more, told with the id of the first; another text is another job.
        let e = run(json!({ "action": "add", "message": "check  THE mail", "cron_expr": "30 8  * * 1-5" })).unwrap_err();
        assert!(e.contains(&id), "{e}");
        assert!(run(json!({ "action": "create", "message": "Check the news", "cron_expr": "30 8 * * 1-5" })).is_ok());
        for (args, why) in [
            (json!({ "every_seconds": 30 }), "1"),
            (json!({ "cron_expr": "*/20 * * * * *" }), "1"),
            (json!({ "cron_expr": "0 9 30 2 *" }), ""),
            (json!({ "at": "2020-01-01T09:00" }), "not in the future: it is"),
            (json!({ "in_minutes": 5, "every_seconds": 600 }), "exactly one of"),
            (json!({ "every_seconds": 600, "only_on_change": true }), "needs check"),
            (json!({}), "add needs one of"),
        ] {
            let mut a = args.clone();
            (a["action"], a["message"]) = (json!("add"), json!("x"));
            assert!(run(a).unwrap_err().contains(why), "{args}");
        }
        let out = run(json!({ "action": "add", "message": "Tea", "in_minutes": 20 })).unwrap();
        assert!(out.contains("(in 20 min;"), "{out}");
        // Pause, change, resume, remove; one that is over cannot be resumed.
        assert!(run(json!({ "action": "pause", "job_id": id })).unwrap().contains("; paused"));
        assert!(run(json!({ "action": "update", "job_id": id, "cron_expr": "0 7 * * *" })).unwrap().contains("cron `0 7 * * *`; paused"));
        assert!(run(json!({ "action": "enable", "job_id": id })).unwrap().contains("next run"));
        update_jobs(&cfg, |jobs| jobs.iter_mut().filter(|j| j.schedule.kind == "at").for_each(|j| (j.enabled, j.schedule.at_ms) = (false, Some(1)))).unwrap();
        let tea = load_jobs(&cfg).pop().unwrap().id;
        assert!(run(json!({ "action": "resume", "job_id": tea })).is_err());
        assert!(run(json!({ "action": "update", "job_id": tea, "in_minutes": 90 })).unwrap().contains("(in 90 min;"), "a new time switches it on");
        assert!(run(json!({ "action": "delete", "job_id": tea })).unwrap().contains("Removed"));
        assert!(run(json!({ "action": "remove", "job_id": tea })).unwrap_err().contains("action=list"));
        assert_eq!(run(json!({ "action": "list" })).unwrap().matches("  task: ").count(), 2);
        for i in 2..MAX_JOBS {
            run(json!({ "action": "add", "message": format!("job {i}"), "every_seconds": 3600 })).unwrap();
        }
        assert!(run(json!({ "action": "add", "message": "one too many", "every_seconds": 3600 })).unwrap_err().contains("50 jobs"));
        let _ = fs::remove_dir_all(root);
    }

    fn in_folder() -> (Config, PathBuf) {
        let root = std::env::temp_dir().join(format!("pb-cronstore-{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.to_string_lossy().to_string();
        fs::create_dir_all(root.join("cron")).unwrap();
        (cfg, root)
    }

    /// The workspace is nanobot's: its jobs come along, and its file stays as it is.
    #[test]
    fn a_list_of_nanobot_is_taken_over_not_overwritten() {
        let (mut cfg, root) = in_folder();
        cfg.channels.insert("telegram".into(), json!({ "enabled": true }));
        let file = root.join("cron").join("jobs.json");
        let soon = Utc::now().timestamp_millis() + 3_600_000;
        let one = |id: &str, schedule: Value, payload: Value, next: i64| json!({ "id": id, "name": id, "enabled": true, "schedule": schedule, "payload": payload, "state": { "nextRunAtMs": next, "lastRunAtMs": null, "lastStatus": null, "lastError": null, "runHistory": [] }, "createdAtMs": 1, "updatedAtMs": 1, "deleteAfterRun": id == "once" });
        let say = |text: &str, key: &str| json!({ "kind": "agent_turn", "message": text, "deliver": false, "channel": null, "to": null, "channelMeta": {}, "sessionKey": key });
        let theirs = json!({ "version": 1, "jobs": [
            one("dream", json!({ "kind": "every", "atMs": null, "everyMs": 7_200_000, "expr": null, "tz": null }), json!({ "kind": "system_event", "message": "" }), soon),
            one("once", json!({ "kind": "at", "atMs": soon }), say("uống thuốc", "websocket:abc"), soon),
            one("daily", json!({ "kind": "cron", "expr": "0 9 * * *", "tz": null }), json!({ "kind": "agent_turn", "message": "tin sáng", "channel": "telegram", "to": "42" }), 1_000),
            one("far", json!({ "kind": "cron", "expr": "0 9 * * *", "tz": "Antarctica/Troll" }), say("x", "cli:direct"), soon),
        ] })
        .to_string();
        fs::write(&file, &theirs).unwrap();
        let out = tool(&cfg, &json!({ "action": "add", "message": "Nhắc tôi lúc 15:00", "in_minutes": 20 }), None).unwrap();
        assert!(out.contains("Created job"), "{out}");
        assert_eq!(fs::read_to_string(&file).unwrap(), theirs);
        let jobs = load_jobs(&cfg);
        assert_eq!(jobs.iter().map(|j| j.name.as_str()).collect::<Vec<_>>(), ["once", "daily", "far", "Nhắc tôi lúc 15:00"]);
        assert_eq!((jobs[0].next_run_at_ms, jobs[0].delete_after_run, jobs[0].session_key.as_deref()), (Some(soon), true, Some("websocket:abc")));
        assert_eq!((jobs[1].next_run_at_ms, jobs[1].enabled, jobs[1].session_key.as_deref()), (None, true, Some("telegram:42")), "its missed runs are not made up for");
        assert!(!jobs[2].enabled && jobs[2].last_error.as_deref().is_some_and(|e| e.contains("Antarctica")) && jobs[2].session_key.is_none());
        // From now on the lists are apart.
        fs::write(&file, theirs.replace("uống thuốc", "khác")).unwrap();
        assert!(remove_job(&cfg, "daily").unwrap() && !remove_job(&cfg, "daily").unwrap());
        assert_eq!(load_jobs(&cfg)[0].message, "uống thuốc");
        assert!(store_trouble(&cfg).is_none());
        // With only its housekeeping in it, or with nothing, it is nanobot's all the same.
        fs::remove_file(root.join("cron").join("jobs.puni.json")).unwrap();
        fs::write(&file, r#"{"version": 1, "jobs": []}"#).unwrap();
        add_job(&cfg, "a".into(), "a".into(), cron("0 9 * * *"), None, false).unwrap();
        assert!(fs::read_to_string(&file).unwrap().contains("version") && load_jobs(&cfg).len() == 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_damaged_list_is_put_aside_and_the_rest_goes_on() {
        let good = serde_json::to_value(new_job("Trà".into(), "pha trà".into(), cron("0 9 * * *"), None)).unwrap();
        for (bytes, left) in [(Vec::new(), 0), (vec![0u8; 512], 0), (br#"{"jobs": [{"id": "a", "na"#.to_vec(), 0), (json!({ "jobs": [{ "id": "b" }, good] }).to_string().into_bytes(), 1)] {
            let (cfg, root) = in_folder();
            fs::write(root.join("cron").join("jobs.json"), &bytes).unwrap();
            assert!(store_trouble(&cfg).is_some());
            assert_eq!(load_jobs(&cfg).len(), left);
            add_job(&cfg, "Nhắc".into(), "họp".into(), cron("0 15 * * *"), None, false).unwrap();
            assert_eq!(load_jobs(&cfg).len(), left + 1, "saved");
            assert!(store_trouble(&cfg).is_none());
            let aside = fs::read_dir(root.join("cron")).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("jobs.broken-")).unwrap();
            assert_eq!(fs::read(aside.path()).unwrap(), bytes);
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn nothing_is_promised_that_was_not_saved() {
        let add = |cfg: &Config| tool(cfg, &json!({ "action": "add", "message": "họp", "in_minutes": 20 }), None);
        // A folder where the list should be: it is there and cannot be opened.
        let (cfg, root) = in_folder();
        fs::create_dir_all(root.join("cron").join("jobs.json")).unwrap();
        assert!(add(&cfg).unwrap_err().contains("jobs.json"));
        assert!(add_job(&cfg, "a".into(), "a".into(), cron("0 9 * * *"), None, false).is_err());
        assert!(tool(&cfg, &json!({ "action": "list" }), None).is_err(), "not: there are no jobs");
        assert!(store_trouble(&cfg).is_some());
        let _ = fs::remove_dir_all(root);
        // One where the new list is written.
        let (cfg, root) = in_folder();
        fs::create_dir_all(root.join("cron").join("jobs.json.tmp")).unwrap();
        assert!(add(&cfg).is_err() && load_jobs(&cfg).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn schedules_and_spans_in_words() {
        assert_eq!(describe_schedule(&CronScheduleSpec { kind: "every".into(), every_ms: Some(5_400_000), ..Default::default() }), "every 90 min");
        assert_eq!((span(12_000_000, false), span(7_200_000, true), span(3 * 86_400_000, true)), ("3 h 20 min".into(), "2 giờ".into(), "3 ngày".into()));
        // Slots, forwards and back, meet at the same times.
        let s = cron("0 9 * * *");
        let next = compute_next_run(&s, Utc::now().timestamp_millis()).unwrap();
        assert_eq!((last_slot(&s, next), last_slot(&s, next + 5)), (Some(next), Some(next)));
        assert!(last_slot(&s, next - 1).unwrap() < next);
    }

    fn cron(expr: &str) -> CronScheduleSpec {
        CronScheduleSpec { kind: "cron".into(), expr: Some(expr.into()), ..Default::default() }
    }

    /// Weekdays (Mon = 1 … Sun = 7) of the next `n` runs.
    fn next_weekdays(expr: &str, n: usize) -> Vec<u32> {
        use chrono::Datelike;
        let mut t = Utc::now().timestamp_millis();
        let mut out = Vec::new();
        for _ in 0..n {
            t = compute_next_run(&cron(expr), t).unwrap();
            out.push(Local.timestamp_millis_opt(t).unwrap().weekday().number_from_monday());
        }
        out
    }

    #[test]
    fn cron_weekdays_follow_standard_numbering() {
        assert_eq!(unix_dow_to_crate("1-5"), "2,3,4,5,6");
        assert_eq!(unix_dow_to_crate("0"), "1");
        assert_eq!(unix_dow_to_crate("7"), "1");
        assert_eq!(unix_dow_to_crate("5-7"), "1,6,7");
        assert_eq!(unix_dow_to_crate("MON-FRI"), "MON-FRI");
        assert_eq!(unix_dow_to_crate("*"), "*");
        assert!(next_weekdays("0 9 * * 1-5", 10).iter().all(|d| (1..=5).contains(d)));
        assert!(next_weekdays("0 9 * * MON-FRI", 10).iter().all(|d| (1..=5).contains(d)));
        assert_eq!(next_weekdays("0 9 * * 0", 3), vec![7, 7, 7]);
        assert_eq!(next_weekdays("0 9 * * 6,0", 4).iter().filter(|d| **d >= 6).count(), 4);
        // Six-field expressions keep the `cron` crate's own numbering.
        assert!(validate_schedule(&cron("0 0 9 * * MON")).is_ok());
    }

    #[test]
    fn cron_draft_json_is_parsed_and_checked() {
        let now = Utc::now().timestamp_millis();
        let d = parse_draft(
            "```json\n{\"name\":\"Email\",\"message\":\"Remind me to check email\",\"schedule\":{\"kind\":\"cron\",\"expr\":\"30 8 * * MON-FRI\",\"tz\":null}}\n```",
            now,
        )
        .unwrap();
        assert_eq!(d.name, "Email");
        assert_eq!(d.schedule.kind, "cron");
        assert_eq!(d.schedule.expr.as_deref(), Some("30 8 * * MON-FRI"));
        assert_eq!(d.schedule.tz, None);

        let d = parse_draft(r#"Sure! {"message":"Stretch","schedule":{"kind":"every","every_seconds":3600}}"#, now).unwrap();
        assert_eq!(d.name, "Stretch");
        assert_eq!(d.schedule.every_ms, Some(3_600_000));

        // The kind may be left out; it follows the fields given.
        let d = parse_draft(r#"{"name":"x","message":"y","schedule":{"at":"2999-05-01T10:00:00"}}"#, now).unwrap();
        assert_eq!(d.schedule.kind, "at");
        assert!(d.schedule.at_ms.unwrap() > now);

        let d = parse_draft(r#"{"name":"x","message":"y","schedule":{"kind":"cron","expr":"0 9 * * *","tz":"+09:00"}}"#, now).unwrap();
        assert_eq!(d.schedule.tz.as_deref(), Some("+09:00"));

        assert_eq!(parse_draft(r#"{"error":"Không rõ thời gian"}"#, now).unwrap_err(), "Không rõ thời gian");
        assert!(parse_draft("no json here", now).is_err());
        assert!(parse_draft(r#"{"name":"x","message":"y","schedule":{"kind":"at","at":"2000-01-01T10:00:00"}}"#, now).is_err());
        assert!(parse_draft(r#"{"name":"x","message":"y","schedule":{"kind":"cron","expr":"99 9 * * *"}}"#, now).is_err());
        assert!(parse_draft(r#"{"name":"x","message":"y","schedule":{"kind":"every","every_seconds":0}}"#, now).is_err());
        assert!(parse_draft(r#"{"name":"x","schedule":{"kind":"every","every_seconds":60}}"#, now).is_err());
        assert!(parse_draft(r#"{"name":"x","message":"y","schedule":{"kind":"cron","expr":"0 9 * * *","tz":"Mars/Base"}}"#, now).is_err());
        assert!(parse_draft(r#"{"name":"x","message":"y","schedule":{"kind":"weekly"}}"#, now).is_err());
    }

    /// Fake OpenAI-compatible server: answers every request with `reply` as
    /// streamed text and hands the request bodies to the test.
    async fn fake_model(reply: String) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (reply, tx) = (reply.clone(), tx.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    // Headers, then the body by Content-Length.
                    let body_start = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..body_start]).to_lowercase();
                    let len = head.lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                    while buf.len() < body_start + len {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let _ = tx.send(String::from_utf8_lossy(&buf[body_start..]).to_string());
                    let chunk = json!({ "choices": [{ "delta": { "content": reply } }] });
                    let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                    let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/v1"), rx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cron_draft_from_description_calls_the_model() {
        let reply = r#"{"name":"Check email","message":"Remind me to check my email","schedule":{"kind":"cron","expr":"30 8 * * MON-FRI","tz":null}}"#;
        let (base, mut requests) = fake_model(reply.to_string()).await;
        let root = std::env::temp_dir().join(format!("pb-draft-{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
        cfg.agents.defaults.model = "fake-model".into();
        cfg.agents.defaults.provider = "custom".into();
        cfg.providers.insert(
            "custom".into(),
            crate::config::ProviderConfig { api_base: Some(base), api_key: Some("test".into()), ..Default::default() },
        );
        std::fs::create_dir_all(&root).unwrap();
        let db = crate::db::DbStore::open(&root.join("sessions.sqlite3")).unwrap();
        let state = AppState::new(cfg.clone(), db);

        let draft = draft_from_description(&state, "every weekday at 8:30 remind me to check email").await.unwrap();
        assert_eq!(draft.name, "Check email");
        assert_eq!(draft.schedule.expr.as_deref(), Some("30 8 * * MON-FRI"));
        // The prompt carries the description and the current local time; nothing is saved.
        let sent = requests.recv().await.unwrap();
        assert!(sent.contains("every weekday at 8:30"));
        assert!(sent.contains(&Local::now().format("%Y-%m-%d").to_string()));
        assert!(load_jobs(&cfg).is_empty());
        assert!(draft_from_description(&state, "  ").await.is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cron_planned_runs_are_capped_per_day() {
        let day = Local::now().date_naive().succ_opt().unwrap();
        let from = local_midnight_ms(day).unwrap();
        let to = local_midnight_ms(day.succ_opt().unwrap().succ_opt().unwrap()).unwrap();
        // Two days of an hourly cron, capped at 5 per day.
        let p = planned_runs(&cron("0 * * * *"), None, from, to, 5);
        assert_eq!(p.times.len(), 10);
        assert_eq!(p.more_on.len(), 2);
        // Daily at 09:00: one run per day, nothing more.
        let p = planned_runs(&cron("0 9 * * *"), None, from, to, 5);
        assert_eq!(p.times.len(), 2);
        assert!(p.more_on.is_empty());
        // Interval: steps from the stored next run.
        let every = CronScheduleSpec { kind: "every".into(), every_ms: Some(6 * 3_600_000), ..Default::default() };
        let p = planned_runs(&every, Some(from + 3_600_000), from, to, 10);
        assert_eq!(p.times.first(), Some(&(from + 3_600_000)));
        assert!(p.times.windows(2).all(|w| w[1] - w[0] == 6 * 3_600_000));
        // One-shot outside the window is not listed.
        let at = CronScheduleSpec { kind: "at".into(), at_ms: Some(to + 1), ..Default::default() };
        assert!(planned_runs(&at, None, from, to, 5).times.is_empty());
    }
}
