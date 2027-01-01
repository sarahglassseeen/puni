//! Host supervisor for the isolated `PUNI.exe mascot` DX12 DirectComposition Desktop Pet process.
//!
//! The pet's stderr goes to `<data>/logs/mascot-pet.log` (renamed to
//! `mascot-pet.old.log` past 512 KB), where the host also notes how each pet
//! ended. A pet that dies is started again after 0 s, 2 s, 10 s; three failures
//! within two minutes (or a pet that gives up itself, `FallbackInApp`) put the
//! mascot back into the app, with the reason in `Prefs::mascot_pet_error`
//! (shown in Settings and in the mascot's menu) and a notification. A pet that
//! lost its GPU after it was on screen (`Error { retry: true }`) is started
//! again, unless pets keep losing it soon after they come up (`LOSSES` within
//! `LOSS_WINDOW`); a pet that stayed up for a minute clears the count. The pet's
//! events and its end wake the app, and so does a restart that is due, so all
//! this also happens while the window is hidden in the tray.

use crate::prefs::{PetFailure, Prefs};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Failures counted toward going back into the app: those of the last two minutes.
const STRIKE_WINDOW: Duration = Duration::from_secs(120);
const STRIKES: usize = 3;
/// Pets that lost their GPU before they were up for `HEALTHY_AFTER`: this many
/// within ten minutes (a driver that keeps failing) and she goes back into the app.
const LOSS_WINDOW: Duration = Duration::from_secs(600);
const LOSSES: usize = 5;
/// A pet on screen this long has proven itself: earlier failures are forgotten.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// The wait before the 1st, 2nd and later restarts in a row.
const BACKOFF: [Duration; 3] = [Duration::ZERO, Duration::from_secs(2), Duration::from_secs(10)];
const LOG_ROTATE_BYTES: u64 = 512 * 1024;

/// The pet's log: its stderr, and a line from the host when it ends.
pub fn pet_log_path() -> PathBuf {
    punibot_core::config::data_dir().join("logs").join("mascot-pet.log")
}

/// Opens the log for the next pet's stderr, renaming a full one to `mascot-pet.old.log`.
fn open_pet_log() -> Option<std::fs::File> {
    let log = pet_log_path();
    std::fs::create_dir_all(log.parent()?).ok()?;
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
        let old = log.with_extension("old.log");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&log, &old);
    }
    std::fs::OpenOptions::new().create(true).append(true).open(&log).ok()
}

/// A line from the host in the pet's log.
fn note_in_log(text: &str) {
    if let Some(mut f) = open_pet_log() {
        let _ = writeln!(f, "[host {}] {text}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"));
    }
}

/// What an exit code says (Windows' NTSTATUS codes for the two crashes that matter).
fn exit_words(code: Option<i32>) -> String {
    match code {
        None => "ended without an exit code".into(),
        Some(c) => match c as u32 {
            0xC000_0409 => "exit code 0xC0000409 (a panic: the process aborted)".into(),
            0xC000_0005 => "exit code 0xC0000005 (access violation, usually in the graphics driver)".into(),
            u if u > 0xFFFF => format!("exit code {u:#010X}"),
            _ => format!("exit code {c}"),
        },
    }
}

/// The reason in prefs for what the pet reported (`kind` of its `Error`) or how it ended.
fn failure_kind(pet_kind: Option<&str>, code: Option<i32>) -> &'static str {
    match pet_kind {
        Some("adapter" | "device") => "gpu",
        Some("dcomp") => "dcomp",
        Some("other") => "start",
        // The GPU was lost again and again: the driver resets it.
        Some("lost") => "driver",
        _ if code.is_some_and(|c| c as u32 == 0xC000_0005) => "driver",
        _ => "crash",
    }
}

/// The pet's own account of what went wrong.
#[derive(Debug, Clone, Default)]
struct PetError {
    stage: String,
    kind: String,
    message: String,
    retry: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum HostCmd<'a> {
    Sync {
        lang: &'a str,
        scale: f32,
        click_through: bool,
        desktop_pos: Option<[f32; 2]>,
        dark: bool,
        outfit: &'a str,
    },
    State {
        running: bool,
        streaming: bool,
        typing: bool,
    },
    UserMsg,
    Feel {
        mood: &'a str,
        gesture: Option<&'a str>,
    },
    Called,
    Stream {
        chunk: &'a str,
    },
    Tool {
        name: &'a str,
    },
    TurnDone,
    TurnError {
        error: &'a str,
    },
    Speech {
        speaking: bool,
        level: f32,
        listening: bool,
    },
    Caption {
        text: &'a str,
    },
    Quit,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
enum PetEvent {
    Prefs {
        scale: f32,
        click_through: bool,
        desktop_pos: Option<[f32; 2]>,
        #[serde(default)]
        outfit: String,
    },
    Hide,
    FallbackInApp,
    Said {
        text: String,
    },
    Hush,
    /// The first frame is on screen.
    Ready {
        #[serde(default)]
        adapter: String,
        #[serde(default)]
        dcomp: bool,
    },
    Error {
        #[serde(default)]
        stage: String,
        #[serde(default)]
        kind: String,
        #[serde(default)]
        message: String,
        #[serde(default)]
        retry: bool,
    },
}

#[derive(Clone, PartialEq)]
struct LastSync {
    lang: &'static str,
    scale_q: i32,
    click_through: bool,
    desktop_pos: Option<[i32; 2]>,
    dark: bool,
    outfit: String,
}

struct ChildProcess {
    child: Child,
    tx: Option<mpsc::Sender<String>>,
    rx: mpsc::Receiver<PetEvent>,
    #[cfg(windows)]
    job: Option<isize>,
    /// When its first frame was on screen.
    ready_at: Option<Instant>,
    /// What it said went wrong (the last `Error`).
    error: Option<PetError>,
    /// It gave up: show the mascot inside the app.
    gave_up: bool,
}

impl ChildProcess {
    fn send_json(&self, line: String) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(line);
        }
    }

    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            if let Ok(line) = serde_json::to_string(&HostCmd::Quit) {
                let _ = tx.send(line);
            }
        }
        for _ in 0..8 {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = self.child.kill();
        // (One that hangs in the graphics driver may take long to go: not on the
        // window's time.)
        for _ in 0..25 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        #[cfg(windows)]
        if let Some(h) = self.job.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(h as _);
            }
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
pub struct MascotHost {
    proc: Option<ChildProcess>,
    last_sync: Option<LastSync>,
    last_state: Option<(bool, bool, bool)>,
    /// Speaking, loudness in 1/25 steps, listening: sent when it changes.
    last_speech: Option<(bool, u8, bool)>,
    /// When recent pets failed (only those within `STRIKE_WINDOW` count).
    failures: Vec<Instant>,
    /// When recent pets lost their GPU soon after they came up (within `LOSS_WINDOW`).
    losses: Vec<Instant>,
    /// Restarts in a row without a healthy minute: picks the wait in `BACKOFF`.
    restarts: usize,
    /// No pet is started before this.
    next_start: Option<Instant>,
    /// Lines the pet said, for the app to speak aloud.
    said: Vec<String>,
    /// The pet was clicked while it spoke.
    hushed: bool,
}

impl MascotHost {
    /// Starts a pet. `Err` says why it could not be started. Its events and
    /// its end (stdout closed) wake the app through `wake`.
    fn spawn(&mut self, outfit: &str, wake: &egui::Context) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let stderr = open_pet_log().map(Stdio::from).unwrap_or_else(Stdio::null);
        let mut cmd = Command::new(exe);
        cmd.arg("mascot")
            .arg(outfit)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().map_err(|e| format!("could not start PUNI.exe mascot: {e}"))?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            return Err("no stdin pipe".into());
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err("no stdout pipe".into());
        };

        #[cfg(windows)]
        let job = assign_kill_on_close_job(&child);

        let (tx, wrx) = mpsc::channel::<String>();
        let _ = std::thread::Builder::new().name("puni-mascot-in".into()).spawn(move || {
            let mut stdin = stdin;
            for line in wrx {
                if writeln!(stdin, "{line}").is_err() || stdin.flush().is_err() {
                    break;
                }
            }
        });

        let (ev_tx, rx) = mpsc::channel::<PetEvent>();
        let wake = wake.clone();
        let _ = std::thread::Builder::new().name("puni-mascot-out".into()).spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        let t = l.trim();
                        if !t.is_empty() {
                            if let Ok(ev) = serde_json::from_str::<PetEvent>(t) {
                                if ev_tx.send(ev).is_err() {
                                    return;
                                }
                                // The app may be hidden in the tray with nothing else to do.
                                wake.request_repaint();
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            // The pet ended (or closed its stdout): `poll_and_sync` sees the channel closed.
            drop(ev_tx);
            wake.request_repaint();
        });

        self.proc = Some(ChildProcess {
            child,
            tx: Some(tx),
            rx,
            #[cfg(windows)]
            job,
            ready_at: None,
            error: None,
            gave_up: false,
        });
        Ok(())
    }

    /// Stops the pet and forgets past failures (desktop mode off, or "Try again").
    pub fn stop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            p.shutdown();
        }
        self.forget_sync();
        self.failures.clear();
        self.losses.clear();
        self.restarts = 0;
        self.next_start = None;
    }

    /// A pet that lost its GPU soon after it came up; true when that keeps happening.
    fn lost_gpu(&mut self) -> bool {
        let now = Instant::now();
        self.losses.retain(|t| now.duration_since(*t) < LOSS_WINDOW);
        self.losses.push(now);
        self.losses.len() >= LOSSES
    }

    /// A pet on screen for `HEALTHY_AFTER`: earlier failures and losses no longer count.
    fn healthy(&mut self) {
        self.failures.clear();
        self.losses.clear();
        self.restarts = 0;
    }

    /// A new pet knows nothing: everything is sent to it again.
    fn forget_sync(&mut self) {
        self.last_sync = None;
        self.last_state = None;
        self.last_speech = None;
    }

    /// One more failure; true when there were enough to give up.
    fn strike(&mut self) -> bool {
        let now = Instant::now();
        self.failures.retain(|t| now.duration_since(*t) < STRIKE_WINDOW);
        self.failures.push(now);
        self.failures.len() >= STRIKES
    }

    /// The next pet starts after a wait that grows with the restarts in a row.
    fn schedule_restart(&mut self) {
        let wait = BACKOFF[self.restarts.min(BACKOFF.len() - 1)];
        self.restarts += 1;
        self.next_start = Some(Instant::now() + wait);
    }

    /// The mascot goes back into the app: the reason is kept and told once.
    fn fall_back(&mut self, prefs: &mut Prefs, failure: PetFailure) {
        note_in_log(&format!("the mascot goes back into the app ({}): {}", failure.kind, failure.detail));
        let t = crate::i18n::tr(&prefs.language);
        crate::notify::notify(
            t.mascot_pet_notify_title,
            &format!("{} {}", crate::mascot::pet_failure_words(t, &failure.kind), t.mascot_pet_notify_hint),
        );
        prefs.mascot_desktop_mode = false;
        prefs.mascot_pet_error = Some(failure);
        self.stop();
    }

    /// Reads one event of the running pet. True when `prefs` changed.
    fn on_event(&mut self, ev: PetEvent, prefs: &mut Prefs, dark: bool, hide: &mut bool) -> bool {
        match ev {
            PetEvent::Prefs { scale, click_through, desktop_pos, outfit } => {
                if !outfit.is_empty() {
                    prefs.mascot_outfit = outfit;
                }
                prefs.mascot_scale = scale.clamp(punibot_mascot::SCALE_MIN, punibot_mascot::SCALE_MAX);
                prefs.mascot_click_through = click_through;
                prefs.mascot_desktop_pos = desktop_pos;
                // Avoid echoing the child's own pref update right back to it
                let lang_str = prefs.language.base();
                self.last_sync = Some(LastSync {
                    lang: lang_str,
                    scale_q: (prefs.mascot_scale * 1000.0).round() as i32,
                    click_through: prefs.mascot_click_through,
                    desktop_pos: prefs.mascot_desktop_pos.map(|[x, y]| [(x * 10.0).round() as i32, (y * 10.0).round() as i32]),
                    dark,
                    outfit: prefs.mascot_outfit.clone(),
                });
                true
            }
            PetEvent::Hide => {
                *hide = true;
                true
            }
            PetEvent::FallbackInApp => {
                if let Some(p) = &mut self.proc {
                    p.gave_up = true;
                }
                false
            }
            PetEvent::Said { text } => {
                self.said.push(text);
                false
            }
            PetEvent::Hush => {
                self.hushed = true;
                false
            }
            PetEvent::Ready { adapter, dcomp } => {
                if let Some(p) = &mut self.proc {
                    p.ready_at = Some(Instant::now());
                }
                if !dcomp {
                    note_in_log(&format!("the pet is on screen without DirectComposition ({adapter})"));
                }
                // She made it onto the desktop: an old reason no longer holds.
                prefs.mascot_pet_error.take().is_some()
            }
            PetEvent::Error { stage, kind, message, retry } => {
                if let Some(p) = &mut self.proc {
                    p.error = Some(PetError { stage, kind, message, retry });
                }
                false
            }
        }
    }

    fn send_cmd(&mut self, cmd: &HostCmd<'_>) {
        if let Some(p) = &self.proc {
            if let Ok(line) = serde_json::to_string(cmd) {
                p.send_json(line);
            }
        }
    }

    /// What happens after the pet ended on its own: start another (now or
    /// later) or, after too many failures, go back into the app. True when `prefs` changed.
    fn after_exit(&mut self, mut p: ChildProcess, code: Option<i32>, prefs: &mut Prefs) -> bool {
        p.shutdown();
        self.forget_sync();
        let lived = p.ready_at.map(|t| t.elapsed());
        let how = exit_words(code);
        let said = p.error.as_ref().map(|e| format!("{} ({}, {}): {}", e.stage, e.kind, if e.retry { "retry" } else { "no retry" }, e.message));
        note_in_log(&format!(
            "the pet ended: {how}{}{}",
            lived.map(|d| format!(", {} s after its first frame", d.as_secs())).unwrap_or_else(|| ", before its first frame".into()),
            said.as_deref().map(|s| format!("; it said {s}")).unwrap_or_default()
        ));
        if lived.is_some_and(|d| d >= HEALTHY_AFTER) {
            self.healthy();
        }
        let detail = match &p.error {
            Some(e) => format!("{} ({how})", e.message),
            None => how,
        };
        let failure = PetFailure { kind: failure_kind(p.error.as_ref().map(|e| e.kind.as_str()), code).into(), detail };
        if p.gave_up {
            self.fall_back(prefs, failure);
            return true;
        }
        // The GPU went away after she was on screen (sleep, a driver update):
        // worth another pet, but not without end when it keeps happening soon after she comes up.
        if p.error.as_ref().is_some_and(|e| e.retry) {
            if self.lost_gpu() {
                self.fall_back(prefs, failure);
                return true;
            }
            self.schedule_restart();
            return false;
        }
        if self.strike() {
            self.fall_back(prefs, failure);
            return true;
        }
        self.schedule_restart();
        false
    }

    pub fn poll_and_sync(
        &mut self,
        ctx: &egui::Context,
        prefs: &mut Prefs,
        dark: bool,
        running: bool,
        streaming: bool,
        typing: bool,
    ) -> bool {
        let mut prefs_changed = false;
        let mut hide = false;

        // The events so far; a closed channel means the pet's stdout closed: it is ending.
        let mut events = Vec::new();
        let mut closed = false;
        if let Some(p) = &self.proc {
            loop {
                match p.rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
        }
        for ev in events {
            prefs_changed |= self.on_event(ev, prefs, dark, &mut hide);
        }
        if hide {
            prefs.mascot_enabled = false;
            self.stop();
            return true;
        }

        // A pet that ended (or gave up): its last words first. The reader thread
        // may still hold them (the reason), so wait for it to finish.
        let ended = match self.proc.as_mut().map(|p| p.child.try_wait()) {
            Some(Ok(Some(status))) => Some(status.code()),
            Some(Err(_)) => Some(None),
            _ => None,
        };
        let gave_up = self.proc.as_ref().is_some_and(|p| p.gave_up);
        if ended.is_some() || gave_up || closed {
            if let Some(p) = &self.proc {
                let mut rest = Vec::new();
                while let Ok(ev) = p.rx.recv_timeout(Duration::from_millis(150)) {
                    rest.push(ev);
                }
                for ev in rest {
                    prefs_changed |= self.on_event(ev, prefs, dark, &mut hide);
                }
            }
            if hide {
                prefs.mascot_enabled = false;
                self.stop();
                return true;
            }
            let Some(mut p) = self.proc.take() else { return prefs_changed };
            let code = match ended {
                Some(code) => code,
                // It gave up or closed its stdout and is ending: wait a little
                // for its exit code (`after_exit` ends one that does not end).
                None => {
                    let mut code = None;
                    for _ in 0..10 {
                        if let Ok(Some(status)) = p.child.try_wait() {
                            code = status.code();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    code
                }
            };
            if self.after_exit(p, code, prefs) {
                return true;
            }
        }

        // A pet that stayed on screen for a minute: past failures no longer count.
        if self.proc.as_ref().and_then(|p| p.ready_at).is_some_and(|t| t.elapsed() >= HEALTHY_AFTER)
            && (!self.failures.is_empty() || !self.losses.is_empty() || self.restarts > 0)
        {
            self.healthy();
        }

        if self.proc.is_none() {
            if let Some(at) = self.next_start.filter(|t| Instant::now() < *t) {
                // Nothing else may wake a hidden app: come back when the wait is over.
                ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
                return prefs_changed;
            }
            self.next_start = None;
            if let Err(why) = self.spawn(&prefs.mascot_outfit, ctx) {
                note_in_log(&format!("the pet could not be started: {why}"));
                if self.strike() {
                    self.fall_back(prefs, PetFailure { kind: "spawn".into(), detail: why });
                    return true;
                }
                self.schedule_restart();
                if let Some(at) = self.next_start {
                    ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
                }
                return prefs_changed;
            }
        }

        let lang_str = prefs.language.base();
        let sig = LastSync {
            lang: lang_str,
            scale_q: (prefs.mascot_scale * 1000.0).round() as i32,
            click_through: prefs.mascot_click_through,
            desktop_pos: prefs.mascot_desktop_pos.map(|[x, y]| [(x * 10.0).round() as i32, (y * 10.0).round() as i32]),
            dark,
            outfit: prefs.mascot_outfit.clone(),
        };
        if self.last_sync.as_ref() != Some(&sig) {
            self.last_sync = Some(sig);
            self.send_cmd(&HostCmd::Sync {
                lang: lang_str,
                scale: prefs.mascot_scale,
                click_through: prefs.mascot_click_through,
                desktop_pos: prefs.mascot_desktop_pos,
                dark,
                outfit: &prefs.mascot_outfit,
            });
        }

        let st = (running, streaming, typing);
        if self.last_state != Some(st) {
            self.last_state = Some(st);
            self.send_cmd(&HostCmd::State { running, streaming, typing });
        }

        prefs_changed
    }

    pub fn send_user_message(&mut self) {
        self.send_cmd(&HostCmd::UserMsg);
    }

    pub fn send_feel(&mut self, mood: &str, gesture: Option<&str>) {
        self.send_cmd(&HostCmd::Feel { mood, gesture });
    }

    pub fn send_called(&mut self) {
        self.send_cmd(&HostCmd::Called);
    }

    pub fn send_stream_chunk(&mut self, chunk: &str) {
        self.send_cmd(&HostCmd::Stream { chunk });
    }

    pub fn send_tool(&mut self, name: &str) {
        self.send_cmd(&HostCmd::Tool { name });
    }

    pub fn send_turn_done(&mut self) {
        self.send_cmd(&HostCmd::TurnDone);
    }

    pub fn send_turn_error(&mut self, error: &str) {
        self.send_cmd(&HostCmd::TurnError { error });
    }

    /// Sends the voice state when it changed (loudness rounded to 1/25).
    pub fn send_speech(&mut self, speaking: bool, level: f32, listening: bool) {
        let q = (level.clamp(0.0, 1.0) * 25.0).round() as u8;
        let st = (speaking, q, listening);
        if self.proc.is_some() && self.last_speech != Some(st) {
            self.last_speech = Some(st);
            self.send_cmd(&HostCmd::Speech { speaking, level: q as f32 / 25.0, listening });
        }
    }

    pub fn send_caption(&mut self, text: &str) {
        self.send_cmd(&HostCmd::Caption { text });
    }

    /// Lines the pet said since the last call.
    pub fn take_said(&mut self) -> Vec<String> {
        std::mem::take(&mut self.said)
    }

    /// Whether the pet was clicked to be quiet since the last call.
    pub fn take_hushed(&mut self) -> bool {
        std::mem::take(&mut self.hushed)
    }
}

#[cfg(windows)]
fn assign_kill_on_close_job(child: &Child) -> Option<isize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    unsafe {
        let raw = child.as_raw_handle();
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if set == 0 || AssignProcessToJobObject(job, raw as _) == 0 {
            CloseHandle(job);
            return None;
        }
        Some(job as isize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reason_comes_from_the_pet_or_its_exit_code() {
        let code = |c: u32| Some(c as i32);
        assert_eq!(failure_kind(Some("adapter"), Some(1)), "gpu");
        assert_eq!(failure_kind(Some("device"), Some(1)), "gpu");
        assert_eq!(failure_kind(Some("dcomp"), Some(1)), "dcomp");
        assert_eq!(failure_kind(Some("other"), Some(1)), "start");
        assert_eq!(failure_kind(Some("lost"), Some(3)), "driver");
        assert_eq!(failure_kind(None, code(0xC000_0005)), "driver");
        assert_eq!(failure_kind(Some("panic"), code(0xC000_0409)), "crash");
        assert_eq!(failure_kind(None, None), "crash");
        assert!(exit_words(code(0xC000_0409)).contains("panic"));
        assert!(exit_words(code(0xC000_0005)).contains("graphics driver"));
        assert_eq!(exit_words(code(0xC000_0135)), "exit code 0xC0000135");
        assert_eq!(exit_words(Some(1)), "exit code 1");
    }

    #[test]
    fn three_failures_within_two_minutes_and_waits_that_grow() {
        let mut host = MascotHost::default();
        assert!(!host.strike());
        host.schedule_restart();
        assert!(host.next_start.is_some_and(|t| t <= Instant::now()), "the first restart is at once");
        assert!(!host.strike());
        host.schedule_restart();
        let wait = host.next_start.unwrap().saturating_duration_since(Instant::now());
        assert!(wait > Duration::from_millis(1500) && wait <= Duration::from_secs(2), "{wait:?}");
        host.schedule_restart();
        host.schedule_restart();
        let wait = host.next_start.unwrap().saturating_duration_since(Instant::now());
        assert!(wait > Duration::from_secs(9) && wait <= Duration::from_secs(10), "then 10 s: {wait:?}");
        assert!(host.strike(), "the third failure within two minutes");

        // Failures older than two minutes no longer count.
        let now = Instant::now();
        host.failures = [200, 150].iter().filter_map(|s| now.checked_sub(Duration::from_secs(*s))).collect();
        assert!(!host.strike());

        // Desktop mode off (or "Try again"): a fresh start.
        host.stop();
        assert!(host.failures.is_empty() && host.restarts == 0 && host.next_start.is_none());
    }

    #[test]
    fn a_gpu_lost_again_and_again_ends_the_restarts() {
        let mut host = MascotHost::default();
        for n in 1..LOSSES {
            assert!(!host.lost_gpu(), "loss {n} is started again");
        }
        assert!(host.lost_gpu(), "a driver that keeps failing: back into the app");

        // A pet that stayed up for a minute (or desktop mode off) clears them.
        host.healthy();
        assert!(!host.lost_gpu());
        host.stop();
        assert!(host.losses.is_empty());

        // Losses older than ten minutes no longer count.
        let now = Instant::now();
        host.losses = (0..LOSSES - 1).filter_map(|_| now.checked_sub(LOSS_WINDOW + Duration::from_secs(1))).collect();
        assert!(!host.lost_gpu());
    }

    #[test]
    fn the_pets_events_are_read() {
        let ev: PetEvent = serde_json::from_str(r#"{"ev":"error","stage":"start","kind":"dcomp","message":"no DirectComposition","retry":false}"#).unwrap();
        assert!(matches!(ev, PetEvent::Error { ref kind, retry: false, .. } if kind == "dcomp"));
        let ev: PetEvent = serde_json::from_str(r#"{"ev":"ready","adapter":"NVIDIA GeForce GTX 1050","backend":"Dx12","device_type":"DiscreteGpu","driver":"x","dcomp":true,"size":[1920,1040],"scale":1.0}"#).unwrap();
        assert!(matches!(ev, PetEvent::Ready { dcomp: true, .. }));

        // Ready clears an old reason; FallbackInApp marks the pet as given up.
        let mut host = MascotHost::default();
        let mut prefs = Prefs { mascot_pet_error: Some(PetFailure { kind: "crash".into(), detail: String::new() }), ..Prefs::default() };
        let mut hide = false;
        assert!(host.on_event(PetEvent::Ready { adapter: "x".into(), dcomp: true }, &mut prefs, false, &mut hide));
        assert_eq!(prefs.mascot_pet_error, None);
    }
}
