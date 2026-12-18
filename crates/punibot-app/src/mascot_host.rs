//! Host supervisor for the isolated `PUNI.exe mascot` DX12 DirectComposition Desktop Pet process.

use crate::i18n::Lang;
use crate::prefs::Prefs;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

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
        let _ = self.child.wait();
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
    unplanned_failures: u8,
    /// Lines the pet said, for the app to speak aloud.
    said: Vec<String>,
    /// The pet was clicked while it spoke.
    hushed: bool,
}

impl MascotHost {
    pub fn ensure_running(&mut self, outfit: &str) -> bool {
        if let Some(p) = &mut self.proc {
            match p.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(_)) | Err(_) => {
                    p.shutdown();
                    self.proc = None;
                    self.last_sync = None;
                    self.last_state = None;
                    self.last_speech = None;
                    self.unplanned_failures = self.unplanned_failures.saturating_add(1);
                    if self.unplanned_failures >= 3 {
                        return false;
                    }
                }
            }
        }
        if self.unplanned_failures >= 3 {
            return false;
        }
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let mut cmd = Command::new(exe);
        cmd.arg("mascot")
            .arg(outfit)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let Ok(mut child) = cmd.spawn() else {
            self.unplanned_failures = self.unplanned_failures.saturating_add(1);
            return false;
        };
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            return false;
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return false;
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
        let _ = std::thread::Builder::new().name("puni-mascot-out".into()).spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        let t = l.trim();
                        if !t.is_empty() {
                            if let Ok(ev) = serde_json::from_str::<PetEvent>(t) {
                                if ev_tx.send(ev).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        self.proc = Some(ChildProcess {
            child,
            tx: Some(tx),
            rx,
            #[cfg(windows)]
            job,
        });
        true
    }

    pub fn stop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            p.shutdown();
        }
        self.last_sync = None;
        self.last_state = None;
        self.last_speech = None;
        self.unplanned_failures = 0;
    }

    fn send_cmd(&mut self, cmd: &HostCmd<'_>) {
        if let Some(p) = &self.proc {
            if let Ok(line) = serde_json::to_string(cmd) {
                p.send_json(line);
            }
        }
    }

    pub fn poll_and_sync(&mut self, prefs: &mut Prefs, dark: bool, running: bool, streaming: bool, typing: bool) -> bool {
        let mut prefs_changed = false;
        let mut fallback = false;
        let mut hide = false;

        if let Some(p) = &self.proc {
            while let Ok(ev) = p.rx.try_recv() {
                match ev {
                    PetEvent::Prefs {
                        scale,
                        click_through,
                        desktop_pos,
                        outfit,
                    } => {
                        if !outfit.is_empty() {
                            prefs.mascot_outfit = outfit;
                        }
                        prefs.mascot_scale = scale.clamp(punibot_mascot::SCALE_MIN, punibot_mascot::SCALE_MAX);
                        prefs.mascot_click_through = click_through;
                        prefs.mascot_desktop_pos = desktop_pos;
                        prefs_changed = true;
                        // Avoid echoing the child's own pref update right back to it
                        let lang_str = if prefs.language == Lang::En { "en" } else { "vi" };
                        self.last_sync = Some(LastSync {
                            lang: lang_str,
                            scale_q: (prefs.mascot_scale * 1000.0).round() as i32,
                            click_through: prefs.mascot_click_through,
                            desktop_pos: prefs.mascot_desktop_pos.map(|[x, y]| [(x * 10.0).round() as i32, (y * 10.0).round() as i32]),
                            dark,
                            outfit: prefs.mascot_outfit.clone(),
                        });
                    }
                    PetEvent::Hide => {
                        hide = true;
                        prefs_changed = true;
                    }
                    PetEvent::FallbackInApp => {
                        fallback = true;
                        prefs_changed = true;
                    }
                    PetEvent::Said { text } => self.said.push(text),
                    PetEvent::Hush => self.hushed = true,
                }
            }
        }

        if hide {
            prefs.mascot_enabled = false;
            self.stop();
            return prefs_changed;
        }
        if fallback {
            prefs.mascot_desktop_mode = false;
            self.stop();
            return prefs_changed;
        }

        if !self.ensure_running(&prefs.mascot_outfit) {
            // Permanent DirectComposition init failure -> fall back seamlessly to In-App mode
            prefs.mascot_desktop_mode = false;
            return true;
        }

        let lang_str = if prefs.language == Lang::En { "en" } else { "vi" };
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
