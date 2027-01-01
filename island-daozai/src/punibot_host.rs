//! punibot integration: when punibot starts Daozai (`daozai.exe --punibot
//! <port>`), the two talk in JSON lines over Daozai's stdin (punibot → island)
//! and stdout (island → punibot). When stdin closes, punibot has quit and
//! Daozai exits too.
//!
//! punibot → island:
//! - `{"type":"page_key","key":"…"}`: comes first; the address of PUNI's page
//!   answers only with it
//! - `{"type":"alert","title":"…","body":"…"}`: an island notice; with `"chat":"<id>"` its
//!   button opens PUNI at that chat, with `"page":"punibot"` PUNI's page here
//! - `{"type":"todo","text":"…"}`: add a to-do
//! - `{"type":"focus","minutes":n}`: start a focus session of n minutes (it rings also
//!   while the Focus page is switched off)
//! - `{"type":"page","page":"music"|"focus"|…}`: open a page
//! - `{"type":"refresh"}`: PUNI's page data changed
//! - `{"type":"settings_embed","parent":hwnd,"x","y","w","h","tab","dark","bg"}`:
//!   show the settings inside PUNI's window (`punibot_embed`); `parent: 0` closes them
//! - `{"type":"lang","lang":"vi"|"en"}`: PUNI's language
//!
//! island → punibot: `{"type":"ready"}`, `{"type":"ask","prompt":"…"}`
//! (from the punibot status page's field), `{"type":"open_app"}` (at the
//! island's chat; with `"chat"` at that one, `""` = as it is),
//! `{"type":"open_settings","tab":"tab:<n>"|"plugin:<id>"}` (the gear and
//! other links: PUNI shows the section), `{"type":"settings_tabs","tabs":[…]}`,
//! `{"type":"notify","title":"…","body":"…","sound":bool}` (a Windows
//! notification: the island has no tray icon of its own here).
//!
//! The punibot status page is a local JS plugin (`PLUGIN_ID`) that reads
//! `http://127.0.0.1:<port>/island/status?key=…`, served by punibot.

use crate::extras::{Alert, AlertSource, Place};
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
    #[cfg(test)]
    tests::SENT.with(|sent| sent.borrow_mut().push(v.clone()));
    if !connected() {
        return;
    }
    let _g = OUT.lock();
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// Have PUNI show a Windows notification (nothing without PUNI).
pub fn notify(title: &str, body: &str, sound: bool) {
    send(json!({ "type": "notify", "title": title, "body": body, "sound": sound }));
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

/// What PUNI sends, for the tests of other modules.
#[cfg(test)]
pub(crate) fn receive(message: Value) {
    INBOX.lock().unwrap().push(message);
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

    /// The button of one of PUNI's notices.
    pub(crate) fn punibot_open(&mut self, place: &Place) {
        #[cfg(feature = "sdk-js")]
        if *place == Place::IslandPage && self.plugins.status_pages().any(|(id, _)| id == PLUGIN_ID) {
            self.show_status_page(PLUGIN_ID);
            return;
        }
        // (Without PUNI's page here, the same conversation is in PUNI.)
        send(match place {
            Place::App(chat) => json!({ "type": "open_app", "chat": chat }),
            Place::IslandPage => json!({ "type": "open_app" }),
        });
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
                    let place = if s("page") == "punibot" { Place::IslandPage } else { Place::App(s("chat")) };
                    // (Not for Windows: PUNI shows its own notifications there.)
                    self.enqueue_alert(Alert {
                        source: AlertSource::Puni(place), title, body: s("body"), page: usize::MAX,
                        at: self.t, duration: 8.0, bluetooth: None, meeting: None, unread: None,
                    }, false);
                }
                "todo" => {
                    let text = s("text");
                    if !text.is_empty() {
                        self.todos.items.insert(0, crate::model::TodoItem::new(text.clone()));
                        // The one the user is changing right now went down a place with the rest.
                        if let Some(index) = self.editing.as_mut() {
                            *index += 1;
                        }
                        if let Some(draft) = self.task_dialog.as_mut() {
                            draft.index += 1;
                        }
                        self.todos.save();
                        self.alert(crate::tr!("已添加待办", "To-do added", "Đã thêm việc cần làm"), text, crate::app::TODO_PAGE, false);
                    }
                }
                "focus" => {
                    let minutes = m.get("minutes").and_then(|v| v.as_u64()).unwrap_or(25).clamp(1, 180);
                    self.pomo.phase = crate::app::Phase::Focus;
                    self.pomo.reset_remaining(minutes as f32 * 60.0);
                    self.pomo.running = true;
                    self.pomo.by_puni = true;
                    self.alert(crate::tr!("专注开始", "Focus started", "Đã bắt đầu tập trung"), crate::tr!("{minutes} 分钟", "{minutes} min", "{minutes} phút";), crate::app::FOCUS_PAGE, false);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, Cmd};
    use eframe::egui::{self, Pos2, Rect, Vec2};

    thread_local! {
        /// What the island of this test told PUNI.
        pub(super) static SENT: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn sent() -> Vec<Value> {
        SENT.with(|sent| sent.take())
    }

    fn island(name: &str) -> (egui::Context, App) {
        let dir = std::env::temp_dir().join(format!("puni-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("DAOZAI_DATA_DIR", &dir);
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, Default::default());
        app.settings.notifications = true;
        crate::locale::set(crate::locale::Language::Vietnamese);
        (ctx, app)
    }

    /// One frame with the notice alone: its texts, and where each stands.
    fn frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Vec<(String, Pos2)> {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
            events,
            ..Default::default()
        };
        let output = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::new()).show(ctx, |ui| {
                let Some(alert) = app.notice.clone() else { return };
                let panel = Rect::from_min_size(Pos2::ZERO, Vec2::new(334.0, 44.0));
                app.draw_notice(&crate::paint::Card::new(ui, panel.min, panel), panel, &alert, &mut Vec::new());
            });
        });
        output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some((text.galley.text().to_string(), text.visual_bounding_rect().center())),
            _ => None,
        }).collect()
    }

    /// PUNI sends a notice, and the user presses its button.
    fn told_and_pressed(ctx: &egui::Context, app: &mut App, message: Value) {
        INBOX.lock().unwrap().push(message);
        app.punibot_poll();
        app.tick_alerts();
        assert!(!app.pending.iter().any(|cmd| matches!(cmd, Cmd::Notify(..))), "Windows has PUNI's own notification already");
        sent();
        frame(ctx, app, vec![]);
        let texts = frame(ctx, app, vec![]);
        let at = texts.iter().find(|(text, _)| text == "Xem").unwrap_or_else(|| panic!("no button: {texts:?}")).1;
        let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        for event in [egui::Event::PointerMoved(at), button(true), button(false)] {
            frame(ctx, app, vec![event]);
        }
        assert!(app.notice.is_none());
    }

    #[test]
    fn the_button_of_a_notice_opens_puni_at_its_chat() {
        let _guard = crate::ui_tests::ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (ctx, mut app) = island("notices");
        for (message, opens) in [
            (json!({ "type": "alert", "title": "Báo cáo tháng", "body": "Đã xong.", "chat": "chat-1" }), json!({ "type": "open_app", "chat": "chat-1" })),
            (json!({ "type": "alert", "title": "Nhắc bạn", "body": "Uống nước nhé" }), json!({ "type": "open_app", "chat": "" })),
            // Its page is not on this island: PUNI has the same conversation.
            (json!({ "type": "alert", "title": "PUNI", "body": "Xin chào", "page": "punibot" }), json!({ "type": "open_app" })),
        ] {
            // Whatever page was open last, it stays, and so do the settings and the focus timer.
            for page in [crate::app::MUSIC_PAGE, crate::app::FOCUS_PAGE, crate::app::CALENDAR_PAGE] {
                app.settings.visible_pages[page] = true;
                app.show_page(page);
                told_and_pressed(&ctx, &mut app, message.clone());
                assert_eq!(sent(), [opens.clone()]);
                assert_eq!(app.page(), page);
                assert!(!app.pomo.running && !app.settings_open);
            }
        }
    }

    #[cfg(feature = "sdk-js")]
    #[test]
    fn the_answer_to_a_question_on_the_island_opens_its_page() {
        let _guard = crate::ui_tests::ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (ctx, mut app) = island("page");
        let manifest = write_plugin(&crate::model::config_dir().join("punibot-plugin")).unwrap();
        app.plugins.punibot_bootstrap(&manifest, "http://127.0.0.1:9/island/status?key=k").unwrap();
        app.show_page(crate::app::FOCUS_PAGE);
        told_and_pressed(&ctx, &mut app, json!({ "type": "alert", "title": "PUNI", "body": "Xin chào", "page": "punibot" }));
        assert!(app.open && app.is_plugin_status_page());
        assert!(sent().is_empty() && !app.pomo.running && !app.settings_open);
    }

    /// Enter would write what the user typed over another to-do.
    #[test]
    fn a_todo_of_puni_moves_the_one_being_changed() {
        let _guard = crate::ui_tests::ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (_ctx, mut app) = island("todos");
        app.todos.items = ["A", "B"].into_iter().map(crate::model::TodoItem::new).collect();
        app.editing = Some(1);
        receive(json!({ "type": "todo", "text": "Gọi mẹ" }));
        app.punibot_poll();
        assert_eq!(app.todos.items.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["Gọi mẹ", "A", "B"]);
        assert_eq!(app.todos.items[app.editing.unwrap()].text, "B");
        // The same in the window for its text and its time.
        app.editing = None;
        app.open_task_dialog(1);
        receive(json!({ "type": "todo", "text": "Mua sữa" }));
        app.punibot_poll();
        assert_eq!(app.todos.items[app.task_dialog.as_ref().unwrap().index].text, "A");
        assert!(app.editing.is_none());
    }

    #[test]
    fn a_focus_timer_is_told_in_the_language_of_the_interface() {
        let _guard = crate::ui_tests::ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (_ctx, mut app) = island("focus");
        for (language, title, body) in [
            (crate::locale::Language::Vietnamese, "Đã bắt đầu tập trung", "25 phút"),
            (crate::locale::Language::English, "Focus started", "25 min"),
            (crate::locale::Language::Chinese, "专注开始", "25 分钟"),
        ] {
            crate::locale::set(language);
            receive(json!({ "type": "focus", "minutes": 25 }));
            app.punibot_poll();
            let told = app.history.iter().any(|alert| alert.title == title && alert.body == body);
            assert!(told && app.pomo.running, "{body}");
        }
    }

    #[test]
    fn puni_shows_the_islands_windows_notifications() {
        sent();
        notify("Việc đến hạn", "Gọi mẹ", true);
        assert_eq!(sent(), [json!({ "type": "notify", "title": "Việc đến hạn", "body": "Gọi mẹ", "sound": true })]);
    }
}
