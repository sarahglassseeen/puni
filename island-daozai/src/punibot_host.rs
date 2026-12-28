//! punibot integration: when punibot starts Daozai (`daozai.exe --punibot
//! <port>`), the two talk in JSON lines over Daozai's stdin (punibot → island)
//! and stdout (island → punibot). When stdin closes, punibot has quit and
//! Daozai exits too.
//!
//! punibot → island:
//! - `{"type":"page_key","key":"…"}`: comes first; the address of PUNI's page
//!   answers only with it
//! - `{"type":"alert","title":"…","body":"…"}`: an island notice
//! - `{"type":"todo","text":"…"}`: add a to-do
//! - `{"type":"focus","minutes":n}`: start a focus session of n minutes
//! - `{"type":"page","page":"music"|"focus"|…}`: open a page
//! - `{"type":"refresh"}`: PUNI's page data changed
//! - `{"type":"settings_embed","parent":hwnd,"x","y","w","h","tab","dark","bg"}`:
//!   show the settings inside PUNI's window (`punibot_embed`); `parent: 0` closes them
//! - `{"type":"lang","lang":"vi"|"en"}`: PUNI's language
//!
//! island → punibot: `{"type":"ready"}`, `{"type":"ask","prompt":"…"}`
//! (from the punibot status page's field), `{"type":"open_app"}`,
//! `{"type":"open_settings","tab":"tab:<n>"|"plugin:<id>"}` (the gear and
//! other links: PUNI shows the section), `{"type":"settings_tabs","tabs":[…]}`.
//!
//! The punibot status page is a local JS plugin (`PLUGIN_ID`) that reads
//! `http://127.0.0.1:<port>/island/status?key=…`, served by punibot.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Mutex, OnceLock};

pub const PLUGIN_ID: &str = "punibot.island";

static CONNECTED: AtomicBool = AtomicBool::new(false);
static PORT: AtomicU16 = AtomicU16::new(0);
static CLOSED: AtomicBool = AtomicBool::new(false);
static INBOX: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static OUT: Mutex<()> = Mutex::new(());
static PAGE_KEY: Mutex<String> = Mutex::new(String::new());
static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();

/// `--punibot <port>` on the command line.
pub fn port_from_args() -> Option<u16> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == "--punibot")?;
    args.get(i + 1).and_then(|p| p.parse().ok())
}

pub fn connected() -> bool {
    CONNECTED.load(Ordering::Relaxed)
}

pub fn port() -> u16 {
    PORT.load(Ordering::Relaxed)
}

/// punibot closed our stdin: time to exit.
pub fn closed() -> bool {
    CLOSED.load(Ordering::Relaxed)
}

/// Start listening to punibot.
pub fn start(port: u16) {
    if CONNECTED.swap(true, Ordering::Relaxed) {
        return;
    }
    PORT.store(port, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("punibot-host".into())
        .spawn(|| {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
                if let Ok(mut inbox) = INBOX.lock() {
                    inbox.push(v);
                }
                wake();
            }
            CLOSED.store(true, Ordering::Relaxed);
            wake();
        })
        .ok();
    send(json!({ "type": "ready" }));
}

/// Give the egui context, so messages from punibot wake the UI.
pub fn set_context(ctx: &eframe::egui::Context) {
    let _ = CTX.set(ctx.clone());
}

fn wake() {
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

/// Send one message to punibot.
pub fn send(v: Value) {
    if !connected() {
        return;
    }
    let _g = OUT.lock();
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// The language PUNI asked for (`--lang`), when started by PUNI: the island
/// always follows PUNI's language.
pub fn host_language() -> Option<crate::locale::Language> {
    if !connected() {
        return None;
    }
    let args: Vec<String> = std::env::args().collect();
    let lang = args.iter().position(|a| a == "--lang").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
    Some(language_for(&lang))
}

fn language_for(lang: &str) -> crate::locale::Language {
    use crate::locale::Language;
    if lang.starts_with("zh") {
        Language::Chinese
    } else if lang.starts_with("en") {
        Language::English
    } else {
        Language::Vietnamese
    }
}

/// Messages that arrived since the last call.
pub fn take() -> Vec<Value> {
    INBOX.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
}

/// The page index for a page name.
pub fn page_index(name: &str) -> Option<usize> {
    use crate::app::*;
    Some(match name {
        "music" => MUSIC_PAGE,
        "focus" | "timer" => FOCUS_PAGE,
        "water" | "health" => WATER_PAGE,
        "shelf" => SHELF_PAGE,
        "todo" | "tasks" => TODO_PAGE,
        "mail" => MAIL_PAGE,
        "quota" => QUOTA_PAGE,
        "calendar" => CALENDAR_PAGE,
        "weather" => WEATHER_PAGE,
        "performance" => PERFORMANCE_PAGE,
        "wireless" | "bluetooth" => BLUETOOTH_PAGE,
        _ => return None,
    })
}

/// The bundled punibot status-page plugin, written to `dir` (manifest path returned).
pub fn write_plugin(dir: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("plugin.json"), PLUGIN_JSON)?;
    std::fs::write(dir.join("main.js"), PLUGIN_JS)?;
    std::fs::write(dir.join("cover.png"), PLUGIN_COVER)?;
    Ok(dir.join("plugin.json"))
}

const PLUGIN_JSON: &str = include_str!("../assets/punibot-plugin/plugin.json");
const PLUGIN_JS: &str = include_str!("../assets/punibot-plugin/main.js");
const PLUGIN_COVER: &[u8] = include_bytes!("../assets/punibot-plugin/cover.png");

impl crate::app::App {
    /// Install and authorize the punibot plugin (once, as soon as PUNI has sent
    /// the key of its page).
    #[cfg(feature = "sdk-js")]
    pub fn punibot_bootstrap(&mut self) {
        let key = PAGE_KEY.lock().map(|k| k.clone()).unwrap_or_default();
        if key.is_empty() {
            return;
        }
        let dir = crate::model::config_dir().join("punibot-plugin");
        let url = format!("http://127.0.0.1:{}/island/status?key={key}", port());
        match write_plugin(&dir) {
            Ok(manifest) => {
                if let Err(e) = self.plugins.punibot_bootstrap(&manifest, &url) {
                    eprintln!("punibot plugin: {e}");
                }
            }
            Err(e) => eprintln!("punibot plugin files: {e}"),
        }
    }

    /// Apply the messages punibot sent.
    pub fn punibot_poll(&mut self) {
        for m in take() {
            let s = |k: &str| m.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            match m.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "page_key" => {
                    if let Ok(mut k) = PAGE_KEY.lock() {
                        *k = s("key");
                    }
                    #[cfg(feature = "sdk-js")]
                    self.punibot_bootstrap();
                }
                "alert" => {
                    let title = if s("title").is_empty() { "punibot".to_string() } else { s("title") };
                    let page = self.page();
                    self.alert(title, s("body"), page, false);
                }
                "todo" => {
                    let text = s("text");
                    if !text.is_empty() {
                        self.todos.items.insert(0, crate::model::TodoItem::new(text.clone()));
                        self.todos.save();
                        self.alert(crate::tr!("已添加待办", "To-do added", "Đã thêm việc cần làm"), text, crate::app::TODO_PAGE, false);
                    }
                }
                "focus" => {
                    let minutes = m.get("minutes").and_then(|v| v.as_u64()).unwrap_or(25).clamp(1, 180);
                    self.pomo.phase = crate::app::Phase::Focus;
                    self.pomo.reset_remaining(minutes as f32 * 60.0);
                    self.pomo.running = true;
                    self.alert(crate::tr!("专注开始", "Focus started", "Đã bắt đầu tập trung"), format!("{minutes} min"), crate::app::FOCUS_PAGE, false);
                }
                // PUNI's page data changed: show it now, not at the next 5 s poll.
                "refresh" => {
                    #[cfg(feature = "sdk-js")]
                    self.plugins.refresh_soon(PLUGIN_ID);
                }
                "settings_embed" => {
                    let target = crate::punibot_embed::parse(&m);
                    if let Some(t) = &target {
                        self.punibot_select_settings_tab(&t.tab);
                        self.settings_open = true;
                    } else {
                        self.settings_open = false;
                    }
                    crate::punibot_embed::set(target);
                }
                "lang" => {
                    let lang = language_for(&s("lang"));
                    if self.settings.language != lang {
                        self.settings.language = lang;
                        self.settings.save();
                    }
                    crate::locale::set(lang);
                }
                "page" => {
                    let name = s("page");
                    if name == "punibot" || name == "assistant" {
                        #[cfg(feature = "sdk-js")]
                        self.show_status_page(PLUGIN_ID);
                    } else if let Some(i) = page_index(&name) {
                        self.show_page(i);
                    }
                }
                _ => {}
            }
        }
        // A link inside the embedded settings moved to another section: PUNI
        // highlights it (it answers with a new embed for that section).
        if self.settings_open {
            if let Some(t) = crate::punibot_embed::target() {
                let cur = self.punibot_settings_tab_id();
                if let Ok(mut last) = LAST_TAB.lock() {
                    if cur == t.tab {
                        last.clear();
                    } else if *last != cur {
                        send(json!({ "type": "open_settings", "tab": cur.clone() }));
                        *last = cur;
                    }
                }
            }
        }
        // PUNI lists the settings sections itself: tell it when they change.
        let tabs = serde_json::Value::Array(self.punibot_settings_tabs());
        if let Ok(mut last) = LAST_TABS.lock() {
            if *last != tabs {
                send(json!({ "type": "settings_tabs", "tabs": tabs.clone() }));
                *last = tabs;
            }
        }
    }
}

static LAST_TABS: Mutex<serde_json::Value> = Mutex::new(serde_json::Value::Null);
static LAST_TAB: Mutex<String> = Mutex::new(String::new());
