//! Main window: session sidebar, chat thread, composer.

use eframe::egui::{self, Color32, Key, RichText, Stroke};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use punibot_core::commands::{self, UserInput};
use punibot_core::goals::Goal;
use punibot_core::events::{chat_id_of, local_session_key, AgentEvent, BusEvent, ToolEventInfo, LOCAL_SESSION_PREFIX};
use punibot_core::plan_mode;
use punibot_core::runtime::Runtime;
use punibot_core::session_search::{fold, Hit, Passage};
use punibot_core::sessions::{self, SessionSummary, Truncated};
use punibot_core::state::{AppState, WorkspaceScope};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::docks::{self, Docks, Need};
use crate::i18n::{tr, Tr};
use crate::icons::{self, Icon};
use crate::platform;
use crate::prefs::{Prefs, ThemeChoice};
use crate::settings::SettingsWindow;
use crate::style;
use crate::thread::{Item, Live, Thread, ToolStatus};
use crate::tray::{self, Tray, TrayAction};

/// How many events of a chat's history are read at first, and with each click
/// on "Show older messages".
const HISTORY: usize = 600;

struct Chat {
    chat_id: String,
    key: String,
    temporary: bool,
    /// Came in through Telegram/Discord/…: shown read-only here.
    external: bool,
    scope: WorkspaceScope,
    preset: Option<String>,
    thread: Thread,
    goal: Option<Goal>,
    /// Plan mode, and asking before each change.
    modes: plan_mode::Modes,
    /// The thinking level chosen for this chat (`None`: the model's own).
    effort: Option<String>,
    /// How many events of its history are on screen at most, and whether there
    /// are older ones.
    reach: usize,
    older: bool,
}

/// What the user picked in a message's context menu.
enum ItemAction {
    Copy(String),
    /// Write this message anew: its words, its files, when it was sent.
    Edit(String, Vec<String>, i64),
    /// Fork keeping everything created before this time (`None`: everything).
    Fork(Option<i64>),
    /// Read an answer aloud.
    Speak(String),
}

/// What stands in the composer.
#[derive(Debug, Default, Clone, PartialEq)]
struct Composed {
    text: String,
    files: Vec<String>,
}

impl Composed {
    /// The user's newest message in a chat.
    fn last_sent(items: &[Item]) -> Option<Composed> {
        items.iter().rev().find_map(|i| match i {
            Item::User { text, attachments, .. } => Some(Composed { text: text.clone(), files: attachments.clone() }),
            _ => None,
        })
    }

    /// This, with `other` behind it.
    fn and(mut self, other: Composed) -> Composed {
        if self.text.trim().is_empty() {
            self.text = other.text;
        } else if !other.text.trim().is_empty() {
            self.text = format!("{}\n{}", self.text, other.text);
        }
        for f in other.files {
            if !self.files.contains(&f) {
                self.files.push(f);
            }
        }
        self
    }

    /// The message that goes out when `words` were spoken while this stood in
    /// the composer, and what stays there: nobody has sent the draft, and it
    /// may be out of sight. Files without a word belong to what is said about
    /// them, except for `others`.
    fn spoken(self, words: &str, others: &[String]) -> (Composed, Composed) {
        let (along, stay) = if self.text.trim().is_empty() { self.files.into_iter().partition(|f| !others.contains(f)) } else { (Vec::new(), self.files) };
        (Composed { text: words.trim().to_string(), files: along }, Composed { text: self.text, files: stay })
    }
}

/// An older message that is being changed in the composer. It stays in the
/// chat, with all that follows it, until the new one is sent ([`PunibotApp::send`]).
struct Editing {
    /// The key of its chat.
    key: String,
    /// When it was sent and what it says: by that it is found again.
    at_ms: i64,
    text: String,
    /// Its files as they went into the composer.
    files: Vec<String>,
    /// What had stood in the composer.
    before: Composed,
}

impl Editing {
    /// What the composer holds when the edit ends and nothing was sent (`now`
    /// is in it): what was changed, in front of what had stood there. Words
    /// nobody touched are still in the chat.
    fn unsent(self, now: Composed) -> Composed {
        if now.text.trim() == self.text.trim() && now.files == self.files { self.before } else { now.and(self.before) }
    }
}

/// What there is to say about an edit, right above the composer.
enum EditNote {
    /// Files of the message that are not there any more, by name.
    FilesGone(Vec<String>),
    /// It was not sent: a turn runs in the chat.
    Busy,
    /// The older message is not in the chat any more: there is nothing to replace.
    Gone,
    /// It was not sent: the older message could not be taken out.
    Failed,
}

/// The files that are still where they were, and the names of the others. What
/// cannot be said within `wait` counts as there: the window waits for this.
fn still_there(files: Vec<String>, wait: std::time::Duration) -> (Vec<String>, Vec<String>) {
    let found = platform::there_within(&files, wait);
    // (Of messages of old versions only the name is known.)
    let (there, gone): (Vec<_>, Vec<_>) = files.into_iter().zip(found).partition(|(f, found)| *found && std::path::Path::new(f).is_absolute());
    let name = |f: String| std::path::Path::new(&f).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| f.clone());
    (there.into_iter().map(|(f, _)| f).collect(), gone.into_iter().map(|(f, _)| name(f)).collect())
}

/// The model of a chat (`own`: the one it has). While nothing was said in it
/// (`empty`) that is the main model, by name, so that it stays with the chat when
/// another one becomes the main model later. `None`: what the defaults say.
fn preset_of(cfg: &punibot_core::config::Config, own: Option<String>, empty: bool) -> Option<String> {
    if empty {
        return punibot_core::config::main_model(cfg);
    }
    own.filter(|p| cfg.agents.defaults.model_presets.contains_key(p))
}

/// Another model became the main one while nothing was said in this chat: it runs on
/// that one now (`preset`), also where he had picked another here before. The context
/// window and whatever else asks for the chat's model goes by what is kept with it.
fn follow_main_model(state: &AppState, key: &str, preset: Option<&str>) {
    if punibot_core::chat_model::of_chat(state, key).is_some_and(|own| Some(own.as_str()) != preset) {
        punibot_core::chat_model::set(state, key, preset);
    }
}

/// The folders that were chosen for new chats since the start. A chat in one of
/// them has none of its own: it goes along when another one is chosen.
#[derive(Default)]
struct GivenFolders(Vec<String>);

impl GivenFolders {
    /// The settings at the start, and after each change.
    fn note(&mut self, cfg: &punibot_core::config::Config) {
        // (PUNI's own folder too: `/restart` may bring another one.)
        for folder in [cfg.agents.defaults.project_folder.trim(), cfg.agents.defaults.workspace.as_str()] {
            if !folder.is_empty() && !self.0.iter().any(|f| f == folder) {
                self.0.push(folder.to_string());
            }
        }
    }

    /// The user picked it for a chat, which keeps it from now on.
    fn picked(&mut self, folder: &str) {
        self.0.retain(|f| f != folder);
    }
}

/// Whether a pairing request pops up by itself. One that has waited for a day
/// stands in Settings → Channels, or it would come up again with every start.
fn pops_up(request: &serde_json::Value, now: f64) -> bool {
    request["created_at"].as_f64().is_some_and(|at| now - at < 86_400.0)
}

/// Whether this text becomes a message when it is sent. Most commands only
/// answer, or switch something: they take the place of no older message.
fn becomes_a_message(text: &str) -> bool {
    let (head, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    match head {
        "/init" | "/review" => true,
        "/goal" => !rest.trim().is_empty(),
        "/plan" => plan_mode::gives_task(text),
        "/crew" => punibot_core::crew::is_ai_subcommand(rest).is_some(),
        "/theme" => punibot_core::theme::is_request(rest),
        // These are commands only when they stand alone (`commands::submit`).
        "/new" | "/stop" | "/cancel_goal" | "/status" | "/dream" | "/dream-log" | "/usage" | "/todos" | "/commands" | "/agents" | "/restart" | "/help" => !rest.trim().is_empty(),
        _ => !text.starts_with('!') && !commands::COMMANDS.iter().any(|(c, _)| *c == head),
    }
}

/// Cached grouped sidebar indices, rebuilt only when `sessions_rev`, `search`, or the calendar day changes.
#[derive(Default)]
struct SessionGroupsCache {
    rev: u64,
    search: String,
    day: chrono::NaiveDate,
    pinned: Vec<usize>,
    today: Vec<usize>,
    yesterday: Vec<usize>,
    week: Vec<usize>,
    older: Vec<usize>,
    channels: Vec<usize>,
    archived: Vec<usize>,
}

/// Cached thread layout metadata, rebuilt only when `chat_id` or `thread.revision` changes.
#[derive(Default)]
struct ThreadViewCache {
    key: String,
    revision: u64,
    next_user_ts: Vec<Option<i64>>,
    runs: Vec<Option<usize>>,
    assistant_header: Vec<bool>,
}

pub struct PunibotApp {
    rt: Runtime,
    ctx: egui::Context,
    state: Arc<AppState>,
    _instance: platform::InstanceGuard,
    prefs: Prefs,
    events_rx: mpsc::Receiver<BusEvent>,
    lagged: Arc<AtomicBool>,
    tray: Option<Tray>,
    tray_rx: mpsc::Receiver<TrayAction>,
    show_rx: mpsc::Receiver<()>,
    hide_frames: u8,
    /// How many of the first frames still look whether the window is in its place.
    place_frames: u8,
    /// Started in the tray: it was maximized last, and is again when it is shown.
    /// (Its handle: that may be asked for before the first frame, where `hwnd` is
    /// not known yet.)
    maximize: Option<isize>,
    quitting: bool,
    tray_notice_open: bool,

    sessions: Vec<SessionSummary>,
    sessions_rev: u64,
    session_groups: SessionGroupsCache,
    show_archived: bool,
    search: String,
    /// Chats found by what was said in them, and the text they were found for.
    search_hits: (String, Vec<Hit>),
    search_result: Arc<Mutex<Option<(String, Vec<Hit>)>>>,
    searching: bool,
    running: Running,
    /// What the chats at work are writing and running just now, which is in no
    /// history yet: one that is opened then shows it from its beginning.
    live: HashMap<String, Live>,
    /// The models to pick from under the composer, by provider.
    models: crate::model_menu::ModelMenu,

    chat: Chat,
    thread_cache: ThreadViewCache,
    composer: String,
    last_font_check: (usize, u64),
    focus_composer: bool,
    attachments: Vec<String>,
    /// Those that lay there when "Hey PUNI" was heard: whoever calls from
    /// elsewhere does not talk about them.
    before_call: Vec<String>,
    given_folders: GivenFolders,
    /// The pencil: an older message of the open chat is being changed in the
    /// composer, and what there is to say about that.
    editing: Option<Editing>,
    edit_note: Option<EditNote>,
    /// Pictures pasted with Ctrl+V, written to PNG files on a thread of their own.
    pasted: Arc<Mutex<Vec<Result<String, String>>>>,
    /// Ctrl+V was down last frame (for files copied in Explorer).
    paste_down: bool,
    md_cache: CommonMarkCache,
    /// Message under the mouse in the last frame (its action buttons are shown).
    hover_item: Option<usize>,
    /// Index of the message whose Copy button was recently clicked.
    copied_feedback: Option<(usize, std::time::Instant)>,
    renaming: Option<(String, String)>,
    confirm_delete: Option<String>,
    /// Why a chat could not be renamed, archived or deleted, until he has read it.
    failed: Option<String>,
    settings: Option<SettingsWindow>,
    logo: Option<egui::TextureHandle>,
    search_open: bool,
    /// The composer had focus last frame (its card shows a focus ring).
    composer_focused: bool,
    /// Theme the native title bar was last styled for.
    title_bar_dark: Option<bool>,
    /// The main window (its HWND), the parent of the island's settings window.
    hwnd: isize,
    /// A page shown in the main area instead of the chat.
    page: Option<Page>,
    automations: crate::automations_page::AutomationsPage,
    crew_page: crate::crew_page::CrewPage,
    crew_dock_members: Arc<Mutex<Option<Vec<punibot_core::crew::CrewMember>>>>,
    crew_dock_busy: Arc<Mutex<bool>>,
    crew_dock_last: Option<std::time::Instant>,
    skills: crate::skills_page::SkillsPage,
    usage: crate::usage_page::UsagePage,
    /// Item index of the user prompt the navigator jumped to.
    prompt_cursor: Option<usize>,
    /// Scroll the thread so this item is at the top (set by the navigator).
    scroll_to_item: Option<usize>,
    /// The chat that is drawn, and for how many frames.
    drawn: (String, u8),
    /// Scroll to the end, where the work goes on, and stay there.
    scroll_to_end: bool,
    /// Subagents of the open chat, refreshed while active.
    subagents: Vec<serde_json::Value>,
    subagents_at: Option<std::time::Instant>,
    subagent_open: Option<String>,
    /// The owner's rules for the helper dock, read again every few seconds.
    dock_guard: Option<(std::time::Instant, Option<punibot_core::rules::Guard>)>,
    /// Words of helpers as those rules let them be shown, so that they are not
    /// judged anew in every frame.
    dock_fits: HashMap<String, String>,
    /// The task list card above the composer is unfolded.
    todos_open: bool,
    /// Its long list was scrolled to the item in progress once.
    todos_scrolled: bool,
    /// What waits for the user: permissions, questions, plans.
    docks: Docks,
    /// Custom slash commands of the open chat's folder: (folder, read at, (name, description)).
    custom_commands: (String, Option<std::time::Instant>, Vec<(String, String)>),
    /// Pairing codes already shown in a popup, and those waiting to be shown.
    pairing_seen: HashSet<String>,
    pairing_popups: Vec<serde_json::Value>,
    pairing_dirty: bool,
    /// Clicks on a Windows notification: the chat to open.
    notify_rx: mpsc::Receiver<Option<String>>,
    /// Last final answer per chat, for the "turn finished" notification.
    last_answer: HashMap<String, String>,
    /// The microphone, transcription and spoken replies.
    talk: crate::talk::Talk,
    /// The words of a spoken message so far, as last shown in the mascot's bubble.
    heard_shown: Option<String>,
    /// The loaded background picture and the path it came from.
    background: Option<(String, egui::TextureHandle)>,
    /// It is read once more (a theme has set it), and shown until that is done.
    background_again: bool,
    picture: platform::PictureReader,
    /// Quick Remote QR button & popover state in the chat header.
    remote_quick: crate::remote_page::RemoteQuick,
    /// The context inspector window is open.
    context_open: bool,
    /// Interactive 2D mascot in the bottom-right corner.
    mascot: crate::mascot::Mascot,
    /// How much of each streamed answer is on screen: stream id → (characters
    /// shown, time of the last frame). Bursts of the stream come out as a
    /// steady flow of words (`reveal_cut`).
    reveal: HashMap<String, (f32, f64)>,
    /// Items that arrived while the chat was open fade in: (chat key, items
    /// seen, item index → time it appeared).
    appear: (String, usize, HashMap<usize, f64>),
    /// How far the thread is scrolled up from its end, in points.
    thread_from_end: f32,
    /// The user scrolled up (or opened something to read, or jumped to an
    /// older prompt) while the chat grows: it no longer follows its end
    /// until they are back at the bottom.
    detached: Option<Detach>,
    /// The thread was taller than its view in the last frame.
    thread_overflows: bool,
    /// Counts the visits of a chat: each visit gets a fresh scroll state,
    /// which begins at the end.
    visit: u64,
    /// Until when an aim of the view (an item, the end) may still be moving
    /// it: no "the user took over" then.
    aim_until: f64,
    /// The thread's revision and when it last changed (Thinking waits for
    /// half a second of quiet, so a quick reply never flashes it).
    quiet: (u64, f64),
    /// When Windows' animation setting was read last.
    motion_read: Option<std::time::Instant>,
    /// Chats whose turn ended while the user was not looking at them (another
    /// chat open, or the window not in front), and whether it failed: the
    /// sidebar marks them until they are opened.
    unread: HashMap<String, bool>,
    /// When the home screen came into view (its starter cards arrive one by one).
    home_since: Option<f64>,
    /// The list of keyboard shortcuts (Ctrl+/) is open.
    shortcuts_open: bool,
    /// The widget that had the keyboard at the end of the last frame (egui
    /// drops the focus on Esc before the app sees the key).
    focus_prev: Option<egui::Id>,
    /// The "/" command list showed in the last frame, and the composer text
    /// it was closed for with Esc.
    palette_shown: bool,
    palette_dismissed: Option<String>,
    /// Height of the composer's bottom panel in the last frame laid out.
    composer_panel_h: f32,
    /// The chat where a call was just refused with "tell PUNI another way":
    /// its composer asks what to do instead while the turn runs.
    guiding: Option<String>,
    /// Following the end of a growing thread: the offset shown and the end it
    /// glides toward (egui's own stick-to-bottom jumps a line at a time).
    follow: (f32, f32),
    /// Middle-mouse autoscroll state for the main chat thread.
    middle_scroll: crate::scroll_ux::MiddleScroll,
    /// Inner rect of the thread scroll viewport from the last frame.
    thread_rect: egui::Rect,
}

/// The thread no longer follows its end: since when (the number of items
/// then, for the "3 new" count) and whether the view has really left the
/// end since (egui hands a wheel notch out over several frames, and an
/// opened group grows a few frames later: until the view is more than a
/// little way up, being near the end does not mean the user came back).
#[derive(Clone, Copy)]
struct Detach {
    at: usize,
    left: bool,
}

/// How long a turn has worked, leaving out the time it waited for the user
/// (a question or a permission card): the clock next to Thinking blames the
/// model only for its own time.
struct RunClock {
    started: std::time::Instant,
    waited: std::time::Duration,
    waiting_since: Option<std::time::Instant>,
}

impl RunClock {
    fn new() -> Self {
        RunClock { started: std::time::Instant::now(), waited: std::time::Duration::ZERO, waiting_since: None }
    }

    fn set_waiting(&mut self, waiting: bool) {
        match (waiting, self.waiting_since) {
            (true, None) => self.waiting_since = Some(std::time::Instant::now()),
            (false, Some(since)) => {
                self.waited += since.elapsed();
                self.waiting_since = None;
            }
            _ => {}
        }
    }

    fn elapsed(&self) -> std::time::Duration {
        let waited = self.waited + self.waiting_since.map(|s| s.elapsed()).unwrap_or_default();
        self.started.elapsed().saturating_sub(waited)
    }
}

/// The chats a turn runs in, and how long each has worked (for "12 s" next to
/// Thinking), by the id their events carry.
#[derive(Default)]
struct Running(HashMap<String, RunClock>);

impl Running {
    fn contains(&self, chat_id: &str) -> bool {
        self.0.contains_key(chat_id)
    }

    fn begins(&mut self, id: &str) {
        self.0.entry(id.to_string()).or_insert_with(RunClock::new);
    }

    fn ends(&mut self, id: &str) {
        self.0.remove(id);
    }

    /// The turns there are now ([`sessions::running`]): not what the list of
    /// chats says, which lacks temporary and archived chats and a new one
    /// whose row is not written yet.
    fn are(&mut self, at_work: &HashSet<String>) {
        self.0.retain(|c, _| at_work.contains(c));
        for c in at_work {
            self.begins(c);
        }
    }
}

/// Pages opened from the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Automations,
    Crew,
    Skills,
    Usage,
}

impl Page {
    /// `PUNIBOT_DEV_PAGE=automations|crew|agents|skills|usage` opens a page at start (for
    /// looking at a page while working on it).
    fn from_env() -> Option<Page> {
        match std::env::var("PUNIBOT_DEV_PAGE").ok()?.as_str() {
            "automations" => Some(Page::Automations),
            "crew" | "agents" => Some(Page::Crew),
            "skills" => Some(Page::Skills),
            "usage" => Some(Page::Usage),
            _ => None,
        }
    }
}

impl PunibotApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        rt: Runtime,
        instance: platform::InstanceGuard,
        start_hidden: bool,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        let logo = {
            let (rgba, w, h) = crate::icon_rgba();
            let size = [w as usize, h as usize];
            if w > 1 {
                Some(ctx.load_texture("logo", egui::ColorImage::from_rgba_unmultiplied(size, &rgba), egui::TextureOptions::LINEAR))
            } else {
                None
            }
        };

        let mut prefs = Prefs::load();
        // Core's command replies follow the app's language from the start.
        punibot_core::island::set_lang(prefs.language.base());
        if !prefs.mascot_v2_migrated {
            prefs.mascot_v2_migrated = true;
            prefs.mascot_enabled = true;
            prefs.mascot_desktop_mode = true;
            prefs.save();
        }
        // The Windows Run entry is one per user: only the copy on the default
        // data folder may set or move it (never a test copy on PUNIBOT_HOME).
        let custom_home = ["PUNIBOT_HOME", "NANOBOT_HOME"].iter().any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
        if cfg!(debug_assertions) || custom_home {
            // Development builds and test data folders never register themselves to start with Windows.
        } else if !prefs.autostart_initialized {
            // First launch: start with Windows by default. The user can turn it off
            // in Settings or the tray menu, and that choice is kept.
            let _ = platform::enter_autostart();
            prefs.autostart_initialized = true;
            prefs.save();
        } else {
            platform::refresh_autostart_path();
        }
        if !cfg!(debug_assertions) && !custom_home {
            platform::ensure_start_menu_shortcut();
        }
        apply_look(&ctx, &prefs);
        style::apply_theme(&ctx, &punibot_core::theme::resolved_active());
        punibot_core::theme::pictures_are_tried_by(|path| platform::load_image_rgba(path, 64).is_some());

        // The window is there, but not shown yet: it goes where it was last. (Twice:
        // a move to a screen with another scale changes its size.)
        let window = hwnd_of(cc);
        platform::place_window(window, prefs.window);
        platform::place_window(window, prefs.window);
        let maximized = prefs.window.is_some_and(|w| w.maximized);
        if maximized && !start_hidden {
            platform::maximize_unseen(window);
        }

        let state = rt.state.clone();

        // Forward runtime events to the UI thread and wake it (also while hidden).
        let (ev_tx, events_rx) = mpsc::channel();
        let lagged = Arc::new(AtomicBool::new(false));
        {
            let mut bus = state.subscribe();
            let ctx = ctx.clone();
            let lagged = lagged.clone();
            rt.spawn(async move {
                use tokio::sync::broadcast::error::RecvError;
                loop {
                    match bus.recv().await {
                        Ok(ev) => {
                            if ev_tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => lagged.store(true, Ordering::SeqCst),
                        Err(RecvError::Closed) => break,
                    }
                    ctx.request_repaint();
                }
            });
        }

        let (show_tx, show_rx) = mpsc::channel();
        {
            let ctx = ctx.clone();
            instance.listen(move || {
                let _ = show_tx.send(());
                ctx.request_repaint();
            });
        }

        let (tray_tx, tray_rx) = mpsc::channel();
        let wake_ctx = ctx.clone();
        let tray = tray::build(
            tr(&prefs.language),
            crate::icon_rgba(),
            platform::autostart_enabled(),
            prefs.mascot_enabled,
            tray_tx,
            move || wake_ctx.request_repaint(),
        )
        .ok();

        let (notify_tx, notify_rx) = mpsc::channel::<Option<String>>();
        // The island's "Open PUNI" opens its chat, the button of a notice that of the notice, like a toast click.
        let (itx, ictx) = (notify_tx.clone(), ctx.clone());
        punibot_core::island::on_open_app(move |chat| {
            let _ = itx.send(Some(chat).filter(|c| !c.is_empty()));
            ictx.request_repaint();
        });
        let wctx = ctx.clone();
        punibot_core::island::on_wake(move || wctx.request_repaint());
        let nctx = ctx.clone();
        crate::notify::init(move |chat| {
            let _ = notify_tx.send(chat);
            nctx.request_repaint();
        });

        let chat_id = rt.block_on(sessions::new_chat(&state, None));
        let scope = rt.block_on(sessions::scope_for(&state, &chat_id));
        let mut given_folders = GivenFolders::default();
        given_folders.note(&*rt.block_on(state.config.read()));
        let talk = crate::talk::Talk::new(&rt, state.clone(), ctx.clone());
        let mut app = Self {
            state,
            _instance: instance,
            prefs,
            events_rx,
            lagged,
            tray,
            tray_rx,
            show_rx,
            hide_frames: if start_hidden { 3 } else { 0 },
            place_frames: 3,
            maximize: (maximized && start_hidden).then_some(window),
            quitting: false,
            tray_notice_open: false,
            sessions: Vec::new(),
            sessions_rev: 0,
            session_groups: SessionGroupsCache::default(),
            show_archived: false,
            search: String::new(),
            search_hits: Default::default(),
            search_result: Default::default(),
            searching: false,
            running: Running::default(),
            live: HashMap::new(),
            models: Default::default(),
            chat: Chat {
                key: local_session_key(&chat_id),
                chat_id,
                temporary: false,
                external: false,
                scope,
                preset: None,
                thread: Thread::default(),
                goal: None,
                modes: Default::default(),
                effort: None,
                reach: HISTORY,
                older: false,
            },
            thread_cache: ThreadViewCache::default(),
            composer: String::new(),
            last_font_check: (0, 0),
            focus_composer: true,
            attachments: Vec::new(),
            before_call: Vec::new(),
            given_folders,
            editing: None,
            edit_note: None,
            pasted: Default::default(),
            paste_down: false,
            md_cache: CommonMarkCache::default(),
            hover_item: None,
            copied_feedback: None,
            renaming: None,
            confirm_delete: None,
            failed: None,
            settings: None,
            logo,
            search_open: false,
            composer_focused: false,
            title_bar_dark: None,
            hwnd: 0,
            page: Page::from_env(),
            automations: Default::default(),
            crew_page: Default::default(),
            crew_dock_members: Default::default(),
            crew_dock_busy: Default::default(),
            crew_dock_last: None,
            skills: Default::default(),
            usage: Default::default(),
            prompt_cursor: None,
            scroll_to_item: None,
            drawn: Default::default(),
            scroll_to_end: false,
            subagents: Vec::new(),
            subagents_at: None,
            subagent_open: None,
            dock_guard: None,
            dock_fits: HashMap::new(),
            todos_open: true,
            todos_scrolled: false,
            docks: Docks::default(),
            custom_commands: (String::new(), None, Vec::new()),
            pairing_seen: HashSet::new(),
            pairing_popups: Vec::new(),
            pairing_dirty: true,
            notify_rx,
            last_answer: HashMap::new(),
            talk,
            heard_shown: None,
            background: None,
            background_again: false,
            picture: Default::default(),
            remote_quick: Default::default(),
            context_open: false,
            mascot: crate::mascot::Mascot::new(),
            reveal: HashMap::new(),
            appear: (String::new(), 0, HashMap::new()),
            thread_from_end: 0.0,
            detached: None,
            thread_overflows: false,
            visit: 0,
            aim_until: 0.0,
            quiet: (0, 0.0),
            motion_read: None,
            unread: HashMap::new(),
            home_since: None,
            shortcuts_open: false,
            guiding: None,
            focus_prev: None,
            palette_shown: false,
            palette_dismissed: None,
            composer_panel_h: 0.0,
            follow: (0.0, 0.0),
            middle_scroll: crate::scroll_ux::MiddleScroll::default(),
            thread_rect: egui::Rect::NOTHING,
            rt,
            ctx: ctx.clone(),
        };
        app.reload_sessions();
        // A config from before models lived with their providers: its main
        // model becomes one of them (once; nothing changes for the chats).
        app.rt.block_on(async {
            let mut c = app.state.config.write().await;
            if punibot_core::config::adopt_main_model(&mut c) {
                let _ = punibot_core::config::save_config(&c);
            }
        });
        app.reload_presets();
        #[cfg(debug_assertions)]
        if std::env::var("PUNIBOT_DEV_DEMO").is_ok() {
            app.chat.thread = crate::thread::demo();
        }
        // Debug builds: something waits for the user in the open chat. A list of
        // command, danger, long, edit, big, mcp, question, questions, multi, plan, plan-later.
        #[cfg(debug_assertions)]
        if let Ok(kinds) = std::env::var("PUNIBOT_DEV_ASK") {
            docks::demo(&app.rt, &app.state, &app.chat.chat_id, &kinds);
            app.reload_sessions();
        }
        // Debug builds: send this as if it had been said into the microphone.
        #[cfg(debug_assertions)]
        if let Ok(text) = std::env::var("PUNIBOT_DEV_SAY") {
            app.send_spoken(&text);
        }
        // Debug builds: start a hands-free conversation (with PUNIBOT_DEV_MIC_WAV standing in for the microphone).
        #[cfg(debug_assertions)]
        if std::env::var("PUNIBOT_DEV_TALK").is_ok() {
            app.talk.start_conversation();
        }
        if let Ok(page) = std::env::var("PUNIBOT_DEV_PAGE") {
            if let Some(tab) = page.strip_prefix("settings") {
                app.open_settings();
                if let (Some(s), Some(name)) = (app.settings.as_mut(), tab.strip_prefix(':')) {
                    s.show_tab_named(name);
                }
            }
        }
        app
    }

    fn t(&self) -> &'static Tr {
        tr(&self.prefs.language)
    }

    fn reload_sessions(&mut self) {
        let mut list = self.rt.block_on(sessions::list(&self.state, false));
        if self.show_archived {
            list.extend(self.rt.block_on(sessions::list(&self.state, true)));
        }
        self.running.are(&self.rt.block_on(sessions::running(&self.state)));
        for s in &list {
            crate::fonts::ensure_for(&self.ctx, &s.title);
        }
        self.sessions = list;
        self.sessions_rev = self.sessions_rev.wrapping_add(1);
    }

    pub fn reload_presets(&mut self) {
        let cfg = self.rt.block_on(async { self.state.config.read().await.clone() });
        let before = self.models.main.clone();
        self.models.reload(&cfg);
        let empty = self.is_empty_chat();
        self.chat.preset = preset_of(&cfg, self.chat.preset.take(), empty);
        if empty && !self.chat.external && self.models.main != before {
            follow_main_model(&self.state, &self.chat.key, self.chat.preset.as_deref());
        }
    }

    /// Settings were saved: a chat nothing was said in yet works in the folder
    /// that is chosen for new chats now.
    fn follow_folder(&mut self) {
        let cfg = self.rt.block_on(async { self.state.config.read().await.clone() });
        self.given_folders.note(&cfg);
        if self.chat.external || self.chat.temporary || !self.is_empty_chat() {
            return;
        }
        let scope = self.chat.scope.for_next_chat(&cfg, &self.given_folders.0);
        if scope != self.chat.scope {
            self.rt.block_on(sessions::set_scope(&self.state, &self.chat.chat_id, scope.clone()));
            self.chat.scope = scope;
        }
    }

    fn reload_thread(&mut self) {
        // One more than is shown tells whether there are older ones.
        let mut events = self.rt.block_on(sessions::thread_events(&self.state, &self.chat.key, self.chat.reach + 1));
        let more = if self.chat.temporary { 0 } else { events.len().saturating_sub(self.chat.reach) };
        self.chat.older = more > 0;
        events.drain(..more);
        self.chat.thread = if events.is_empty() && self.chat.external {
            Thread::from_messages(&self.rt.block_on(sessions::messages(&self.state, &self.chat.key)), self.live.get(&self.chat.chat_id))
        } else {
            Thread::at_work(&events, self.live.get(&self.chat.chat_id), sessions::queued(&self.state, &self.chat.chat_id))
        };
        for item in &self.chat.thread.items {
            crate::fonts::ensure_for(&self.ctx, item.text());
        }
        // Rebuild the layout cache (the revision of a reloaded thread can repeat).
        self.thread_cache.key.clear();
        self.chat.modes = if self.chat.external { Default::default() } else { plan_mode::modes(&self.state, &self.chat.key) };
        self.chat.effort = if self.chat.external { None } else { punibot_core::effort::of_chat(&self.state, &self.chat.key) };
        self.chat.goal = if self.chat.temporary || self.chat.external {
            None
        } else {
            sessions::goal(&self.state, &self.chat.key)
        };
        // An edit outlives this, unless its message is what has gone.
        if self.editing.as_ref().is_some_and(|e| e.key == self.chat.key && !sessions::has_message(&self.state, &e.key, e.at_ms, &e.text)) {
            self.edit_is_gone();
        }
    }

    /// Reads a longer part of the history; what was at the top stays there.
    fn show_older(&mut self) {
        let history = self.rt.block_on(sessions::thread_events(&self.state, &self.chat.key, usize::MAX));
        self.chat.reach += HISTORY;
        let added = if let Some((added, older)) = self.chat.thread.put_before(&history, HISTORY) {
            self.chat.older = older;
            for item in &self.chat.thread.items[..added] {
                crate::fonts::ensure_for(&self.ctx, item.text());
            }
            added
        } else {
            let before = self.chat.thread.items.len();
            self.reload_thread();
            self.chat.thread.items.len().saturating_sub(before)
        };
        self.scroll_to_item = Some(added);
        // Aimed at more than once, as in a chat that has just been opened.
        self.drawn.1 = 0;
        // They were there before: none of them is news, nor fades in as such.
        if let Some(d) = self.detached.as_mut() {
            d.at += added;
        }
        self.appear = (self.chat.key.clone(), self.chat.thread.items.len(), HashMap::new());
        self.prompt_cursor = None;
        self.hover_item = None;
        self.copied_feedback = None;
    }

    fn open_session(&mut self, s: &SessionSummary) {
        self.unread.remove(&s.chat_id);
        self.page = None;
        self.settings = None;
        self.middle_scroll.cancel();
        // The same chat once more (a click on its notification) keeps what is
        // being written in it.
        if s.key != self.chat.key {
            self.leave_edit();
            self.attachments.clear();
        }
        let external = !s.key.starts_with(LOCAL_SESSION_PREFIX);
        let scope = self.rt.block_on(self.state.resolve_session_scope(&s.key, &s.chat_id));
        self.discard_temporary();
        // The model this chat was given stays with it.
        let preset = sessions::model_preset(&self.state, &s.key).filter(|p| self.models.has(p));
        self.chat = Chat {
            chat_id: s.chat_id.clone(),
            key: s.key.clone(),
            temporary: false,
            external,
            scope,
            preset,
            thread: Thread::default(),
            goal: None,
            modes: Default::default(),
            effort: None,
            reach: if s.key == self.chat.key { self.chat.reach } else { HISTORY },
            older: false,
        };
        self.reload_thread();
        self.subagents.clear();
        self.subagents_at = None;
        self.subagent_open = None;
        self.focus_composer = true;
        // A chat imported from another CLI is brought up to date with it.
        if !external && punibot_core::coding::foreign::is_imported(&self.state, &s.key) {
            let (st, key) = (self.state.clone(), s.key.clone());
            self.rt.spawn(async move {
                let _ = punibot_core::coding::foreign::sync_chat(&st, &key).await;
            });
        }
    }

    fn open_chat_id(&mut self, chat_id: &str) {
        self.reload_sessions();
        let found = self.sessions.iter().find(|s| s.chat_id == chat_id).cloned();
        if let Some(s) = found {
            self.open_session(&s);
        }
    }

    fn discard_temporary(&mut self) {
        if self.chat.temporary {
            self.rt.block_on(sessions::discard_temporary_chat(&self.state, &self.chat.chat_id));
        }
    }

    fn start_new_chat(&mut self, temporary: bool) {
        self.page = None;
        self.settings = None;
        self.middle_scroll.cancel();
        self.leave_edit();
        self.discard_temporary();
        let chat_id = if temporary {
            self.rt.block_on(sessions::new_temporary_chat(&self.state))
        } else {
            // Keep the folder of the chat the user was in.
            let scope = (!self.chat.external && !self.chat.temporary).then(|| self.rt.block_on(async { self.chat.scope.for_next_chat(&*self.state.config.read().await, &self.given_folders.0) }));
            self.rt.block_on(sessions::new_chat(&self.state, scope))
        };
        let scope = self.rt.block_on(sessions::scope_for(&self.state, &chat_id));
        let preset = self.rt.block_on(async { preset_of(&*self.state.config.read().await, None, true) });
        self.chat = Chat {
            key: local_session_key(&chat_id),
            chat_id,
            temporary,
            external: false,
            scope,
            preset,
            thread: Thread::default(),
            goal: None,
            modes: Default::default(),
            effort: None,
            reach: HISTORY,
            older: false,
        };
        self.attachments.clear();
        self.subagents.clear();
        self.subagents_at = None;
        self.subagent_open = None;
        self.focus_composer = true;
    }

    fn take_composed(&mut self) -> Composed {
        Composed { text: std::mem::take(&mut self.composer), files: std::mem::take(&mut self.attachments) }
    }

    fn put_composed(&mut self, c: Composed) {
        (self.composer, self.attachments) = (c.text, c.files);
    }

    /// The files of a message that comes back into the composer. Those that are
    /// gone are named above it.
    fn files_again(&mut self, files: Vec<String>) -> Vec<String> {
        let (there, gone) = still_there(files, std::time::Duration::from_millis(500));
        if !gone.is_empty() {
            self.edit_note = Some(EditNote::FilesGone(gone));
        }
        there
    }

    /// The pencil: the words and files of an older message go into the composer.
    /// Nothing is removed before the new one is sent.
    fn begin_edit(&mut self, text: String, files: Vec<String>, at_ms: i64) {
        self.focus_composer = true;
        if self.editing.as_ref().is_some_and(|e| e.at_ms == at_ms && e.text == text) {
            return;
        }
        self.leave_edit();
        let files = self.files_again(files);
        let before = self.take_composed();
        self.put_composed(Composed { text: text.clone(), files: files.clone() });
        self.editing = Some(Editing { key: self.chat.key.clone(), at_ms, text, files, before });
    }

    /// "Huỷ", Esc: the older message stays as it is, and what had stood in the
    /// composer comes back.
    fn cancel_edit(&mut self) {
        self.edit_note = None;
        if let Some(e) = self.editing.take() {
            self.put_composed(e.before);
            self.focus_composer = true;
        }
    }

    /// The edit ends because something else begins: nothing is removed, and
    /// nothing typed is lost. False when there was none.
    fn leave_edit(&mut self) -> bool {
        self.edit_note = None;
        let Some(e) = self.editing.take() else { return false };
        let now = self.take_composed();
        self.put_composed(e.unsent(now));
        true
    }

    /// The older message is not in the chat any more. What stands in the
    /// composer may be all that is left of it.
    fn edit_is_gone(&mut self) {
        if let Some(e) = self.editing.take() {
            let now = self.take_composed();
            self.put_composed(now.and(e.before));
            self.edit_note = Some(EditNote::Gone);
        }
    }

    fn send(&mut self) {
        let text = self.composer.trim().to_string();
        let Some(e) = self.editing.as_ref().filter(|_| !text.is_empty() || !self.attachments.is_empty()) else {
            return self.send_with(false, false);
        };
        // Only now, and only for a message that takes its place, does the older
        // one go with all that follows it.
        let replaces = becomes_a_message(&text);
        if replaces {
            let made_room = if self.running.contains(&self.chat.chat_id) { Truncated::Busy } else { self.rt.block_on(sessions::truncate_from(&self.state, &e.key, e.at_ms, &e.text)) };
            match made_room {
                Truncated::Done => {}
                Truncated::Busy => {
                    self.edit_note = Some(EditNote::Busy);
                    return;
                }
                Truncated::Gone => return self.edit_is_gone(),
                Truncated::Failed => {
                    self.edit_note = Some(EditNote::Failed);
                    return;
                }
            }
        }
        let before = self.editing.take().map(|e| e.before).unwrap_or_default();
        if replaces {
            self.reload_thread();
            self.chat.thread.clear_interrupted();
        }
        self.send_with(false, replaces);
        self.put_composed(before);
    }

    /// Sends what was said into the microphone: the answer is read aloud.
    fn send_spoken(&mut self, text: &str) {
        // A chat of a channel is only read here: the words begin a chat of their
        // own, behind the page or the settings that may be open.
        if self.chat.external {
            let (page, settings) = (self.page, self.settings.take());
            self.start_new_chat(false);
            (self.page, self.settings) = (page, settings);
        }
        // It is a message of its own: neither an older one that is being changed
        // nor a draft goes out with it. They wait in the composer. Only files
        // that were attached there and then talked about go along.
        let editing = self.leave_edit();
        let composed = self.take_composed();
        let others = if editing {
            composed.files.clone()
        } else if self.talk.was_called() {
            self.before_call.clone()
        } else {
            Vec::new()
        };
        let (said, stays) = composed.spoken(text, &others);
        self.put_composed(said);
        self.send_with(true, false);
        self.put_composed(stays);
    }

    /// `replaces`: it takes the place of an older message.
    fn send_with(&mut self, voice: bool, replaces: bool) {
        let text = self.composer.trim().to_string();
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        self.edit_note = None;
        self.guiding = None;
        // The user follows the turn they start.
        self.detached = None;
        self.scroll_to_end = true;
        // "ok" to a plan that still stands at the end of the chat.
        if plan_mode::is_go_ahead(&text) && self.attachments.is_empty() {
            if let Some(plan) = self.undecided_plan() {
                self.composer.clear();
                self.decide_later(&plan, plan_mode::Decision::Start, "", voice);
                return;
            }
        }
        // To a question on the screen this is the answer: it goes with what is picked there.
        if !voice && self.attachments.is_empty() && self.docks.next_by_text(&self.chat.chat_id, &text) {
            self.composer.clear();
            return;
        }
        self.docks.hand_over(&self.chat.chat_id);
        let is_goal = (text.starts_with("/goal ") && text.len() > 6) || plan_mode::gives_task(&text);
        let is_command = (text.starts_with('/') || text.starts_with('!')) && !is_goal;
        if is_command || replaces && !is_goal {
            // Commands are not stored, so echo them locally. And until a message
            // is there that replaces the first one, the chat would look like a
            // new one, with the home screen.
            self.chat.thread.push_user_echo(text.clone(), self.attachments.clone());
        }
        if !is_command {
            self.talk.await_answer(&self.chat.chat_id, voice, self.chat.external);
        }
        let input = UserInput {
            chat_id: self.chat.chat_id.clone(),
            text,
            attachments: std::mem::take(&mut self.attachments),
            model_preset: self.chat.preset.clone(),
            voice: voice && !is_command,
        };
        let state = self.state.clone();
        self.rt.spawn(async move {
            commands::submit(&state, input).await;
        });
        self.composer.clear();
        self.mascot.on_user_message();
    }

    /// Runs a command for the current chat without showing it in the thread.
    fn run_command(&mut self, text: &str) {
        let input = UserInput { chat_id: self.chat.chat_id.clone(), text: text.to_string(), attachments: vec![], model_preset: None, voice: false };
        let state = self.state.clone();
        self.rt.spawn(async move {
            commands::submit(&state, input).await;
        });
    }

    fn resume(&mut self) {
        self.chat.thread.clear_interrupted();
        let state = self.state.clone();
        let chat_id = self.chat.chat_id.clone();
        self.rt.spawn(async move {
            commands::resume(&state, &chat_id).await;
        });
    }

    fn apply_item_action(&mut self, action: ItemAction) {
        match action {
            ItemAction::Copy(text) => self.ctx.copy_text(text),
            ItemAction::Edit(text, files, at_ms) => self.begin_edit(text, files, at_ms),
            ItemAction::Fork(until) => {
                if let Some(id) = self.rt.block_on(sessions::fork(&self.state, &self.chat.key, until)) {
                    self.open_chat_id(&id);
                }
            }
            ItemAction::Speak(text) => {
                if self.talk.speaking() {
                    self.talk.stop_speaking();
                } else {
                    self.talk.read_aloud(&text);
                }
            }
        }
    }

    fn stop(&mut self) {
        self.talk.stop_speaking();
        let state = self.state.clone();
        let chat_id = self.chat.chat_id.clone();
        self.rt.spawn(async move {
            commands::stop_turn(&state, &chat_id).await;
        });
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hide_frames = 0;
        if let Some(window) = self.maximize.take() {
            platform::maximize_unseen(window);
        }
        if let Some(tray) = &self.tray {
            tray.set_status(None);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.focus_composer = true;
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        if self.lagged.swap(false, Ordering::SeqCst) {
            // Words and ends of it are among what was missed.
            self.live.clear();
            self.reload_sessions();
            self.reload_thread();
        }
        let mut sessions_dirty = false;
        let mut config_dirty = false;
        while let Ok(ev) = self.events_rx.try_recv() {
            let parsed = ev.parsed();
            if let Some(c) = &ev.chat_id {
                match &parsed {
                    AgentEvent::TurnEnd { .. } | AgentEvent::GoalStatus { .. } | AgentEvent::HistoryInvalidated => {
                        self.live.remove(c);
                    }
                    AgentEvent::Delta { .. } | AgentEvent::ReasoningDelta { .. } | AgentEvent::Message { .. } => self.live.entry(c.clone()).or_default().note(&parsed, &ev.payload),
                    _ => {
                        if let Some(live) = self.live.get_mut(c) {
                            live.note(&parsed, &ev.payload);
                        }
                    }
                }
            }
            if ev.payload.get("event").and_then(serde_json::Value::as_str) == Some("pairing_changed") {
                self.pairing_dirty = true;
            }
            // `/restart` read config.json again.
            if ev.payload.get("event").and_then(serde_json::Value::as_str) == Some("config_changed") {
                config_dirty = true;
            }
            // An imported chat got what was said in the other CLI since.
            if ev.payload.get("event").and_then(serde_json::Value::as_str) == Some("thread_synced") && ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) && !self.running.contains(&self.chat.chat_id) {
                self.reload_thread();
            }
            match &parsed {
                AgentEvent::SessionsChanged => sessions_dirty = true,
                AgentEvent::UserMessage { .. } => {
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.mascot.on_user_message();
                    }
                }
                // What the AI feels: shown when those words are said, or at once.
                AgentEvent::Mood { mood, gesture } => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        if !self.talk.on_mood(c, mood, gesture.as_deref()) && c == self.chat.chat_id {
                            self.mascot.feel(mood, gesture.as_deref());
                        }
                    }
                }
                // The AI wants to be heard, though the message was typed.
                AgentEvent::Speak => {
                    if let Some(c) = ev.chat_id.as_deref().filter(|c| *c == self.chat.chat_id) {
                        self.talk.speak_reply(c);
                    }
                }
                AgentEvent::VoiceWait => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_wait(c);
                    }
                }
                AgentEvent::VoiceBye => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_bye(c);
                    }
                }
                AgentEvent::StreamReset { stream_ids } => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_reset(c, stream_ids);
                    }
                }
                AgentEvent::Delta { stream_id, text } => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_delta(c, stream_id, text);
                    }
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.mascot.on_stream_chunk(text);
                    }
                }
                AgentEvent::ReasoningDelta { .. } => {
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.mascot.on_tool_activity("reasoning");
                    }
                }
                AgentEvent::Message { tool_events, .. } if of_an_answer(tool_events) => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_tool(c);
                    }
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.mascot.on_tool_activity(&tool_events[0].name);
                    }
                }
                AgentEvent::FileEdit { .. } => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_tool(c);
                    }
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.mascot.on_tool_activity("edit_file");
                    }
                }
                // An answer that breaks off is none to read out or to tell of.
                AgentEvent::StreamEnd { cut: true, .. } => {}
                // Text that pauses for tool calls: the turn is doing work.
                AgentEvent::StreamEnd { resuming: true, .. } => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_tool(c);
                    }
                }
                AgentEvent::StreamEnd { stream_id, text, resuming: false, .. } => {
                    if let Some(c) = &ev.chat_id {
                        self.last_answer.insert(c.clone(), shown_words(text).into_owned());
                        self.talk.on_final_answer(c, stream_id, text);
                    }
                }
                AgentEvent::TurnEnd { outcome, failure_message, .. } => {
                    if let Some(c) = ev.chat_id.as_deref() {
                        self.talk.on_turn_end(c, outcome);
                        // Finished while the user was not looking: marked in the
                        // sidebar until opened. A stop by the user is no news.
                        let looking = c == self.chat.chat_id && self.page.is_none() && self.settings.is_none() && ctx.input(|i| i.viewport().focused.unwrap_or(true) && !i.viewport().minimized.unwrap_or(false));
                        // A refusal's "tell PUNI another way" ends with its turn.
                        if self.guiding.as_deref() == Some(c) {
                            self.guiding = None;
                        }
                        let quiet = ev.payload.get("quiet").and_then(serde_json::Value::as_bool).unwrap_or(false);
                        if !looking && !quiet && matches!(outcome.as_str(), "completed" | "failed") {
                            self.unread.insert(c.to_string(), outcome == "failed");
                        }
                    }
                    // A level the model refused in that turn leaves the "Thinking" menu.
                    self.models.refresh_efforts();
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.subagents_at = None;
                        let t = tr(&self.prefs.language);
                        if outcome == "failed" {
                            let err = failure_message.as_deref().unwrap_or("");
                            self.mascot.on_turn_error(err, t);
                        } else {
                            self.mascot.on_turn_done();
                        }
                    }
                    if let Some(c) = &ev.chat_id {
                        let answer = self.last_answer.remove(c);
                        let island_answer = answer.clone();
                        // A scheduled run that had nothing to tell, or that will be tried again.
                        let quiet = ev.payload.get("quiet").and_then(serde_json::Value::as_bool).unwrap_or(false);
                        let hidden = ctx.input(|i| i.viewport().minimized.unwrap_or(false) || !i.viewport().focused.unwrap_or(true));
                        // The island's own chat answers on the island: no Windows toast for it.
                        let from_island = *c == punibot_core::island::chat_id() && punibot_core::island::is_running();
                        if self.prefs.notify_on_done && !quiet && !from_island && (hidden || !crate::notify::app_in_foreground()) {
                            let t = self.t();
                            let title = self
                                .sessions
                                .iter()
                                .find(|s| s.chat_id == *c || s.key == *c)
                                .map(|s| s.display_title())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "PUNI".to_string());
                            let body = match (answer, failure_message) {
                                (Some(a), _) if !a.trim().is_empty() => a,
                                (_, Some(f)) => format!("{}: {f}", t.error),
                                _ if outcome == "cancelled" => t.turn_stopped.to_string(),
                                _ => t.turn_done.to_string(),
                            };
                            crate::notify::notify_chat(&title, &body, Some(c));
                            crate::notify::flash_taskbar();
                        }
                        // The island shows finished turns too (not its own: it shows those itself).
                        if !quiet && (hidden || !crate::notify::app_in_foreground()) && *c != punibot_core::island::chat_id() {
                            let title = self.sessions.iter().find(|s| s.chat_id == *c).map(|s| s.display_title()).filter(|s| !s.is_empty()).unwrap_or_else(|| "PUNI".to_string());
                            let body = match (island_answer, failure_message.clone()) {
                                (Some(a), _) if !a.trim().is_empty() => a.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(120).collect(),
                                (_, Some(f)) => format!("{}: {f}", self.t().error),
                                _ if outcome == "cancelled" => self.t().turn_stopped.to_string(),
                                _ => self.t().turn_done.to_string(),
                            };
                            punibot_core::island::notify(&title, &body, Some(c));
                        }
                    }
                }
                // Something waits for the user: tell them when they look elsewhere.
                AgentEvent::ApprovalRequest { summary, .. } => {
                    let first = summary.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                    self.notify_need(ctx, ev.chat_id.as_deref(), &self.t().notify_approval.replace("{x}", first));
                }
                AgentEvent::QuestionRequest { questions, .. } => {
                    let first = questions.first().and_then(|q| q["question"].as_str()).unwrap_or("");
                    self.notify_need(ctx, ev.chat_id.as_deref(), &self.t().notify_question.replace("{x}", first));
                }
                AgentEvent::Plan { title, .. } => {
                    self.notify_need(ctx, ev.chat_id.as_deref(), &self.t().notify_plan.replace("{x}", title));
                }
                AgentEvent::Notification { text, session_key } => {
                    let c = chat_id_of(session_key);
                    // With it: a command he runs himself behind `!` has ended.
                    let ended = ev.payload.get("ended").and_then(serde_json::Value::as_str);
                    // What was posted into a chat is marked in the sidebar until that is
                    // opened: with the window in front nothing else tells of it. (The chat
                    // that is looked at loses its mark at once, in `logic`.)
                    if session_key.starts_with(LOCAL_SESSION_PREFIX) {
                        *self.unread.entry(c.to_string()).or_default() |= ended == Some("failed");
                    }
                    let elsewhere = c != self.chat.chat_id || self.page.is_some() || self.settings.is_some();
                    if self.prefs.notify_on_done && (!crate::notify::app_in_foreground() || ended.is_some() && elsewhere) {
                        crate::notify::notify_chat("PUNI", text, Some(c));
                    }
                    // A background report arrived: hint at it in the tray while the window is hidden.
                    let hidden = ctx.input(|i| i.viewport().minimized.unwrap_or(false) || !i.viewport().focused.unwrap_or(true));
                    // (The island shows it as it shows the end of a turn.)
                    if hidden || !crate::notify::app_in_foreground() {
                        let first: String = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(120).collect();
                        punibot_core::island::notify("PUNI", &first, Some(c));
                    }
                    if hidden {
                        if let Some(tray) = &self.tray {
                            tray.set_status(Some(self.t().notification));
                        }
                    }
                    sessions_dirty = true;
                }
                AgentEvent::GoalStatus { status } => {
                    if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                        self.subagents_at = None;
                    }
                    if let Some(c) = &ev.chat_id {
                        if status == "running" {
                            self.running.begins(c);
                        } else {
                            self.running.ends(c);
                            // What an edit had to wait for is over.
                            if *c == self.chat.chat_id && matches!(self.edit_note, Some(EditNote::Busy)) {
                                self.edit_note = None;
                            }
                        }
                    }
                    sessions_dirty = true;
                }
                // `/model`, or a pick on the phone. The main model may be another one too.
                AgentEvent::ChatModel { .. } => self.reload_presets(),
                AgentEvent::ThemeChanged => self.sync_theme(ctx, true),
                AgentEvent::RemoteChanged => ctx.request_repaint(),
                _ => {}
            }
            if ev.chat_id.as_deref() == Some(self.chat.chat_id.as_str()) {
                if matches!(parsed, AgentEvent::HistoryInvalidated) {
                    self.reload_thread();
                } else {
                    if let Some(text) = ev.payload.get("text").and_then(serde_json::Value::as_str) {
                        crate::fonts::ensure_for(&self.ctx, text);
                    }
                    match &parsed {
                        // (A channel's chat is only looked at here: nothing to steer.)
                        AgentEvent::GoalState { .. } | AgentEvent::PlanMode { .. } | AgentEvent::ChatEffort { .. } if self.chat.external => {}
                        AgentEvent::GoalState { goal } => self.chat.goal = serde_json::from_value(goal.clone()).ok(),
                        AgentEvent::PlanMode { on, asking } => self.chat.modes = plan_mode::Modes { planning: *on, asking: *asking },
                        AgentEvent::ChatEffort { effort } => self.chat.effort = effort.clone(),
                        AgentEvent::ChatModel { preset } => self.chat.preset = preset.clone().filter(|p| self.models.has(p)),
                        AgentEvent::ApprovalRequest { .. } | AgentEvent::QuestionRequest { .. } | AgentEvent::QuestionResolved { .. } | AgentEvent::Plan { .. } => {
                            crate::fonts::ensure_for(&self.ctx, &ev.payload.to_string());
                        }
                        _ => {}
                    }
                    self.chat.thread.apply_raw(&parsed, &ev.payload);
                    // A plan is read from its beginning; once decided, the work goes on below.
                    match parsed {
                        AgentEvent::Plan { .. } => self.scroll_to_item = self.chat.thread.items.len().checked_sub(1),
                        AgentEvent::PlanResolved { .. } => self.scroll_to_end = true,
                        _ => {}
                    }
                }
            }
        }
        if config_dirty {
            self.reload_presets();
            self.follow_folder();
            self.talk.reload_config(&self.state);
        }
        if sessions_dirty {
            self.reload_sessions();
            // The phone may have given the open chat another folder or permission.
            self.chat.scope = self.rt.block_on(self.state.resolve_session_scope(&self.chat.key, &self.chat.chat_id));
        }

        while self.show_rx.try_recv().is_ok() {
            self.show_window(ctx);
        }
        // What the island tells Windows (its own choice in its settings), too: it has no tray icon here.
        for n in punibot_core::island::take_notices() {
            crate::notify::notify_with(&n.title, &n.body, n.sound);
        }
        // The island's gear (or one of its links) opens its settings here.
        if let Some(tab) = punibot_core::island::take_open_settings() {
            self.show_window(ctx);
            if self.settings.is_none() {
                self.open_settings();
            }
            if let Some(win) = self.settings.as_mut() {
                win.open_island(&tab);
            }
        }
        while let Ok(chat) = self.notify_rx.try_recv() {
            self.show_window(ctx);
            if let Some(id) = chat {
                self.page = None;
                self.open_chat_id(&id);
                // Opened to answer: the number keys work at once.
                if docks::need(&id) == Some(Need::Answer) && self.composer.trim().is_empty() {
                    self.docks.take_keyboard = true;
                    self.focus_composer = false;
                }
            }
        }
        while let Ok(action) = self.tray_rx.try_recv() {
            match action {
                TrayAction::Show => self.show_window(ctx),
                TrayAction::NewChat => {
                    self.start_new_chat(false);
                    self.show_window(ctx);
                }
                TrayAction::ToggleMascot => {
                    self.prefs.mascot_enabled = !self.prefs.mascot_enabled;
                    self.prefs.save();
                    self.sync_tray_mascot();
                }
                TrayAction::ToggleAutostart => {
                    // (The click has turned its mark over: that is what was asked for,
                    // also when Windows has changed it since it was drawn.)
                    let on = self.tray.as_ref().map_or_else(|| !platform::autostart_enabled(), |t| t.items.autostart.is_checked());
                    let _ = platform::set_autostart(on);
                    if let Some(t) = &self.tray {
                        t.items.autostart.set_checked(platform::autostart_enabled());
                    }
                }
                TrayAction::Quit => {
                    // First of all: each of the steps below may wait for a program.
                    punibot_core::runtime::must_end();
                    self.keep_place();
                    self.mascot.stop_pet();
                    self.quitting = true;
                    self.release_island_window();
                    // What works behind the window may need a moment to end (see
                    // `Runtime`): nobody has to look at one that stands still.
                    self.tray = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// A chat waits for the user: said aloud when they talk with PUNI in it; a
    /// Windows notification and a notice on the island, like a finished turn,
    /// when the window is not in front.
    fn notify_need(&mut self, ctx: &egui::Context, chat_id: Option<&str>, text: &str) {
        if let Some(c) = chat_id {
            self.talk.on_need(c);
        }
        let hidden = ctx.input(|i| i.viewport().minimized.unwrap_or(false) || !i.viewport().focused.unwrap_or(true));
        let Some(chat_id) = chat_id.filter(|_| hidden || !crate::notify::app_in_foreground()) else { return };
        let title = self.sessions.iter().find(|s| s.chat_id == chat_id).map(|s| s.display_title()).filter(|s| !s.is_empty()).unwrap_or_else(|| "PUNI".to_string());
        if self.prefs.notify_on_done {
            crate::notify::notify_chat(&title, text, Some(chat_id));
            crate::notify::flash_taskbar();
        }
        punibot_core::island::notify(&title, &text.chars().take(120).collect::<String>(), Some(chat_id));
    }

    /// Before quitting: the island's settings window, if it is inside ours, must
    /// not be destroyed with ours (the island would crash), so let it go.
    fn release_island_window(&mut self) {
        punibot_core::island::embed(None);
        platform::release_foreign_children(self.hwnd);
        // Chats that waited for room on the drive get their last chance.
        self.state.db.lock().unwrap().save_again();
    }

    /// Notes where the window stands, for the next start.
    fn keep_place(&mut self) {
        // (Not before it is where it belongs.)
        let Some(mut place) = platform::window_place(self.hwnd).filter(|_| self.place_frames == 0) else { return };
        place.maximized |= self.maximize.is_some();
        if self.prefs.window != Some(place) {
            self.prefs.window = Some(place);
            self.prefs.save();
        }
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        // Also when it is left: nobody tells PUNI that Windows shuts down.
        if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(false)))) {
            self.keep_place();
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            self.keep_place();
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.tray.is_none() {
                // Without a tray icon there would be no way back: really quit.
                punibot_core::runtime::must_end();
                self.quitting = true;
                self.release_island_window();
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if !self.prefs.tray_notice_shown {
                self.tray_notice_open = true;
            } else {
                self.talk.end_lesson();
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }
    }

    fn ensure_session_groups(&mut self) {
        let today_date = chrono::Local::now().date_naive();
        if self.session_groups.rev == self.sessions_rev
            && self.session_groups.search == self.search
            && self.session_groups.day == today_date
        {
            return;
        }
        let g = &mut self.session_groups;
        g.rev = self.sessions_rev;
        g.search = self.search.clone();
        g.day = today_date;
        g.pinned.clear();
        g.today.clear();
        g.yesterday.clear();
        g.week.clear();
        g.older.clear();
        g.channels.clear();
        g.archived.clear();

        let query = fold(self.search.trim());
        let today_start = today_date
            .and_hms_opt(0, 0, 0)
            .and_then(|d| d.and_local_timezone(chrono::Local).single())
            .map(|d| d.timestamp_millis())
            .unwrap_or(0);
        let day = 86_400_000i64;
        for (idx, s) in self.sessions.iter().enumerate() {
            if !query.is_empty()
                && !fold(&s.display_title()).contains(&query)
                && !fold(&s.preview).contains(&query)
            {
                continue;
            }
            if s.archived {
                g.archived.push(idx);
            } else if s.pinned {
                g.pinned.push(idx);
            } else if !s.key.starts_with(LOCAL_SESSION_PREFIX) {
                g.channels.push(idx);
            } else if s.activity_ms >= today_start {
                g.today.push(idx);
            } else if s.activity_ms >= today_start - day {
                g.yesterday.push(idx);
            } else if s.activity_ms >= today_start - 7 * day {
                g.week.push(idx);
            } else {
                g.older.push(idx);
            }
        }
    }

    /// Looks for the text of the search box in the messages of all chats, away
    /// from the UI thread. One search at a time: what is typed meanwhile comes next.
    fn search_messages(&mut self, ctx: &egui::Context) {
        let done = self.search_result.lock().unwrap().take();
        if let Some(found) = done {
            self.searching = false;
            for text in found.1.iter().flat_map(|h| h.passages.first().map(|p| &p.text).into_iter().chain([&h.title])) {
                crate::fonts::ensure_for(ctx, text);
            }
            self.search_hits = found;
        }
        let text = self.search.trim().to_string();
        if text.chars().count() < 2 {
            self.search_hits = Default::default();
            return;
        }
        if self.searching || self.search_hits.0 == text {
            return;
        }
        self.searching = true;
        let (state, out, ctx) = (self.state.clone(), self.search_result.clone(), ctx.clone());
        self.rt.spawn(async move {
            let hits = sessions::search(&state, &text, 20).await;
            *out.lock().unwrap() = Some((text, hits));
            ctx.request_repaint();
        });
    }

    /// Opens a chat by its key, also one that is archived and not listed.
    fn open_key(&mut self, key: &str) {
        let listed = self.sessions.iter().find(|s| s.key == key).cloned();
        let found = listed.or_else(|| self.rt.block_on(sessions::list(&self.state, true)).into_iter().find(|s| s.key == key));
        if let Some(s) = found {
            self.open_session(&s);
        }
    }

    // ---------------------------------------------------------------- sidebar

    /// The sidebar: the logo row, the app's sections as plain rows, the
    /// chats grouped by day, and at the foot Settings, theme and mascot.
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = *style::palette(ui);
        let dark = ui.visuals().dark_mode;
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 46.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            if let Some(tex) = &self.logo {
                ui.add(egui::Image::new((tex.id(), egui::vec2(22.0, 22.0))).corner_radius(6.0));
                ui.add_space(2.0);
            }
            ui.label(style::strong("PUNI", 15.0).color(p.fg));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(2.0);
                if style::icon_button(ui, Icon::PANEL_LEFT, t.collapse_sidebar).clicked() {
                    self.prefs.sidebar_collapsed = true;
                    self.prefs.save();
                }
            });
        });

        ui.spacing_mut().item_spacing.y = 2.0;
        if style::nav_row_hint(ui, Icon::PLUS, t.new_chat, false, Some("Ctrl+N")).clicked() {
            self.start_new_chat(false);
        }
        if style::nav_row_hint(ui, Icon::SEARCH, t.search, self.search_open, Some("Ctrl+K")).clicked() {
            self.search_open = !self.search_open;
            if !self.search_open {
                self.search.clear();
            } else {
                ui.ctx().memory_mut(|m| m.request_focus(egui::Id::unique("sidebar-search")));
            }
        }
        for (page, icon, label) in [
            (Page::Automations, Icon::CLOCK, t.nav_automations),
            (Page::Crew, Icon::DELEGATION, t.nav_crew),
            (Page::Skills, Icon::BLOCKS, t.nav_skills),
            (Page::Usage, Icon::CHART, t.nav_usage),
        ] {
            if style::nav_row(ui, icon, label, self.page == Some(page) && self.settings.is_none()).clicked() {
                self.settings = None;
                self.page = if self.page == Some(page) { None } else { Some(page) };
                self.middle_scroll.cancel();
            }
        }
        let channels_open = self.settings.as_ref().is_some_and(|w| w.on_channels());
        if style::nav_row(ui, Icon::MESSAGE, t.channels, channels_open).clicked() {
            // (An open window only turns to that page: what is being typed in it stays.)
            if self.settings.is_none() {
                self.open_settings();
            }
            if let Some(w) = self.settings.as_mut() {
                w.show_channels();
            }
        }
        if self.search_open || !self.search.is_empty() {
            ui.add_space(6.0);
            let r = style::search_input(ui, "sidebar-search", &mut self.search, t.search, ui.available_width());
            if (r.has_focus() || r.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.search.clear();
                self.search_open = false;
                r.surrender_focus();
            }
        }
        ui.add_space(6.0);

        self.ensure_session_groups();
        self.search_messages(ui.ctx());

        let mut open: Option<usize> = None;
        let mut open_hit: Option<(String, Option<Passage>)> = None;
        let avail = ui.available_height() - 50.0;
        let list = egui::ScrollArea::vertical().id_salt("session-list").max_height(avail.max(60.0)).auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let groups = [
                (t.pinned, std::mem::take(&mut self.session_groups.pinned)),
                (t.group_today, std::mem::take(&mut self.session_groups.today)),
                (t.group_yesterday, std::mem::take(&mut self.session_groups.yesterday)),
                (t.group_week, std::mem::take(&mut self.session_groups.week)),
                (t.group_older, std::mem::take(&mut self.session_groups.older)),
                (t.channels, std::mem::take(&mut self.session_groups.channels)),
                (t.archive, std::mem::take(&mut self.session_groups.archived)),
            ];
            for (title, indices) in &groups {
                if indices.is_empty() {
                    continue;
                }
                // A group folds when its caption is clicked (kept for the run).
                let fold_id = egui::Id::unique(("chat-group-open", *title));
                let group_open = ui.data_mut(|d| *d.get_temp_mut_or(fold_id, true));
                if group_caption(ui, title, group_open).clicked() {
                    ui.data_mut(|d| d.insert_temp(fold_id, !group_open));
                }
                if !group_open {
                    continue;
                }
                for &idx in indices {
                    if self.session_row(ui, idx) {
                        open = Some(idx);
                    }
                }
            }
            // Then the chats where it was said, and those whose title has the words
            // in another order or that are archived (those above are not shown twice).
            let above: HashSet<&str> = groups.iter().flat_map(|(_, v)| v).filter_map(|i| self.sessions.get(*i)).map(|s| s.key.as_str()).collect();
            let hits: Vec<&Hit> = self.search_hits.1.iter().filter(|h| (h.in_title || !h.passages.is_empty()) && !above.contains(h.key.as_str())).collect();
            if !hits.is_empty() {
                let fold_id = egui::Id::unique(("chat-group-open", t.search_messages));
                let hits_open = ui.data_mut(|d| *d.get_temp_mut_or(fold_id, true));
                if group_caption(ui, t.search_messages, hits_open).clicked() {
                    ui.data_mut(|d| d.insert_temp(fold_id, !hits_open));
                }
                for h in hits.into_iter().filter(|_| hits_open) {
                    if hit_row(ui, h, t.new_chat) {
                        open_hit = Some((h.key.clone(), h.passages.first().cloned()));
                    }
                }
            }
            // Restore cached Vecs without reallocating.
            let mut it = groups.into_iter().map(|(_, v)| v);
            self.session_groups.pinned = it.next().unwrap_or_default();
            self.session_groups.today = it.next().unwrap_or_default();
            self.session_groups.yesterday = it.next().unwrap_or_default();
            self.session_groups.week = it.next().unwrap_or_default();
            self.session_groups.older = it.next().unwrap_or_default();
            self.session_groups.channels = it.next().unwrap_or_default();
            self.session_groups.archived = it.next().unwrap_or_default();
            ui.add_space(8.0);
        });
        // The list fades out at an edge where more chats lie beyond it.
        style::edge_fades(ui.painter(), &list, style::palette(ui).sidebar, 16.0);
        if let Some(idx) = open {
            if let Some(s) = self.sessions.get(idx).cloned() {
                self.open_session(&s);
            }
        }
        if let Some((key, passage)) = open_hit {
            self.open_key(&key);
            // To the message it was found by; a long chat may not hold it any more.
            self.scroll_to_item = passage.filter(|_| self.chat.key == key).and_then(|p| self.chat.thread.item_of(&p));
        }

        // Foot: Settings as a row, then archive, theme and the mascot.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(6.0);
            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 34.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let w = (ui.available_width() - 98.0).max(60.0);
                let settings_resp = ui.allocate_ui(egui::vec2(w, 34.0), |ui| style::nav_row(ui, Icon::SETTINGS, t.settings, self.settings.is_some() && !channels_open)).inner;
                if settings_resp.clicked() {
                    if self.settings.is_some() {
                        self.settings = None;
                    } else {
                        self.open_settings();
                    }
                }
                if style::icon_button_sized(ui, Icon::ARCHIVE, t.archived_chats, 30.0, self.show_archived).clicked() {
                    self.show_archived = !self.show_archived;
                    self.reload_sessions();
                }
                if style::icon_button_sized(ui, if dark { Icon::SUN } else { Icon::MOON }, t.toggle_theme, 30.0, false).clicked() {
                    let mode = if dark { "light" } else { "dark" };
                    self.prefs.theme = if dark { ThemeChoice::Light } else { ThemeChoice::Dark };
                    let _ = punibot_core::theme::set_mode(None, mode);
                    apply_look(ui.ctx(), &self.prefs);
                    self.prefs.save();
                }
                // The mascot: a dot on the button while it is on.
                let mresp = style::icon_button_sized(ui, Icon::SPARKLES, t.mascot_toggle_tip, 30.0, false);
                if self.prefs.mascot_enabled {
                    ui.painter().circle_filled(mresp.rect.right_top() + egui::vec2(-6.0, 6.0), 2.5, p.accent);
                }
                if mresp.clicked() {
                    self.prefs.mascot_enabled = !self.prefs.mascot_enabled;
                    self.prefs.save();
                    self.sync_tray_mascot();
                }
                mresp.context_menu(|ui| self.mascot_context_menu(ui));
            });
            let r = ui.available_rect_before_wrap();
            ui.painter().hline((r.left() - 8.0)..=(r.right() + 8.0), r.bottom() - 4.0, Stroke::new(1.0, p.border));
        });
    }

    fn session_row(&mut self, ui: &mut egui::Ui, idx: usize) -> bool {
        let Some(s) = self.sessions.get(idx).cloned() else {
            return false;
        };
        let t = self.t();
        let p = *style::palette(ui);
        let dark = ui.visuals().dark_mode;
        let on_chat = self.page.is_none() && self.settings.is_none();
        let selected = s.key == self.chat.key && on_chat;
        let running = self.running.contains(&s.chat_id);
        // 36 px of hit area with no gap to the next row, so moving down the
        // list never crosses a strip that belongs to no row; the fill sits 1 px in.
        let (hit, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), egui::Sense::click());
        let rect = hit.shrink2(egui::vec2(0.0, 1.0));
        let menu_id = egui::Id::unique(("session-more", &s.key));
        let menu_open = egui::Popup::is_id_open(ui.ctx(), menu_id);
        let hovered = resp.hovered() || ui.rect_contains_pointer(rect) || menu_open;

        // Same cream selection and orange marker as `style::nav_row`, eased.
        let _ = dark;
        let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), selected, 0.16);
        let ht = ui.ctx().animate_bool_with_time(resp.id.with("hover"), hovered, 0.14);
        let fill = style::mix(style::mix(Color32::TRANSPARENT, p.sidebar_hover, ht), p.sidebar_selected, on);
        if fill.a() > 0 {
            ui.painter().rect_filled(rect, 8.0, fill);
        }
        let _ = on;

        let mut x = rect.left() + 10.0;
        if !s.key.starts_with(LOCAL_SESSION_PREFIX) {
            icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(x + 8.0, rect.center().y), egui::vec2(15.0, 15.0)), Icon::MESSAGE, if selected { p.accent } else { p.sidebar_muted });
            x += 22.0;
        }

        // Something waits for the user: a question mark that stands still. Also
        // without a turn, when a helper that outlived it asks.
        let waits = docks::need(&s.chat_id).is_some();
        if waits {
            // It may go without an event (the call was dropped).
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
        }
        let unread = self.unread.get(&s.chat_id).copied();
        let mut right = 8.0;
        if hovered {
            right += 24.0;
        } else if running || waits || unread.is_some() {
            right += 18.0;
        }
        let mark = egui::pos2(rect.right() - 12.0, rect.center().y);
        if waits && !hovered {
            icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.right() - 14.0, rect.center().y), egui::vec2(16.0, 16.0)), Icon::HELP, p.accent);
        } else if running && !hovered {
            // At work: an orange dot with a faint halo. It stands still: the
            // chat itself shows the motion, and the list stays calm.
            ui.painter().circle_filled(mark, 5.5, p.accent.gamma_multiply(0.22));
            ui.painter().circle_filled(mark, 3.0, p.accent);
        } else if let (Some(failed), false) = (unread, hovered) {
            // Done while the user looked elsewhere (red when it failed).
            ui.painter().circle_filled(mark, 3.5, if failed { p.danger } else { p.fg });
        }

        let max_w = (rect.right() - x - right).max(24.0);
        let color = if selected || hovered { p.fg } else { p.sidebar_fg };
        let font = egui::FontId::proportional(14.0);
        let mut job = egui::text::LayoutJob::simple_singleline(s.display_title(), font, color);
        job.wrap = egui::text::TextWrapping { max_width: max_w, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
        let galley = ui.painter().layout_job(job);
        ui.painter().galley(egui::pos2(x, rect.center().y - galley.size().y / 2.0), galley, color);

        // Trailing hover "..." button for discoverable Pin/Rename/Archive/Delete.
        let mut more_clicked = false;
        if hovered {
            let more_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 15.0, rect.center().y), egui::vec2(22.0, 22.0));
            let mresp = ui.interact(more_rect, ui.make_persistent_id(("session-more-btn", &s.key)), egui::Sense::click());
            if mresp.hovered() || menu_open {
                ui.painter().rect_filled(more_rect, 6.0, p.secondary);
            }
            icons::paint(ui.painter(), egui::Rect::from_center_size(more_rect.center(), egui::vec2(14.0, 14.0)), Icon::MORE, if mresp.hovered() || menu_open { p.fg } else { p.sidebar_muted });
            if mresp.clicked() {
                more_clicked = true;
            }
            let _ = egui::Popup::from_toggle_button_response(&mresp)
                .id(menu_id)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    ui.set_min_width(188.0);
                    self.session_menu_items(ui, &s, t);
                });
        }

        let resp = match &s.project_path {
            _ if waits => resp.on_hover_text(t.needs_you),
            _ if unread.is_some() => resp.on_hover_text(if unread == Some(true) { t.unread_failed } else { t.unread_done }),
            Some(path) => resp.on_hover_text(path),
            None => resp,
        };
        let clicked = resp.clicked() && !more_clicked && !selected;
        resp.context_menu(|ui| {
            ui.set_min_width(188.0);
            self.session_menu_items(ui, &s, t);
        });
        clicked
    }

    fn session_menu_items(&mut self, ui: &mut egui::Ui, s: &SessionSummary, t: &Tr) {
        if style::menu_action(ui, Icon::PIN, if s.pinned { t.unpin } else { t.pin }, false).clicked() {
            self.rt.block_on(sessions::set_pinned(&self.state, &s.key, !s.pinned));
            ui.close();
        }
        if style::menu_action(ui, Icon::PENCIL, t.rename, false).clicked() {
            self.renaming = Some((s.key.clone(), s.display_title()));
            ui.close();
        }
        if style::menu_action(ui, if s.archived { Icon::ARCHIVE_RESTORE } else { Icon::ARCHIVE }, if s.archived { t.unarchive } else { t.archive }, false).clicked() {
            if !s.archived && s.key == self.chat.key {
                self.leave_edit();
            }
            self.failed = self.rt.block_on(sessions::set_archived(&self.state, &s.key, !s.archived)).err();
            ui.close();
        }
        style::menu_separator(ui);
        if style::menu_action(ui, Icon::TRASH, t.delete, true).clicked() {
            self.confirm_delete = Some(s.key.clone());
            ui.close();
        }
    }

    // ------------------------------------------------------------------ chat

    fn header(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = *style::palette(ui);
        // The chat's bar: its title on the left, its tools on the right.
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 34.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            if self.prefs.sidebar_collapsed {
                if style::icon_button(ui, Icon::PANEL_LEFT, t.expand_sidebar).clicked() {
                    self.prefs.sidebar_collapsed = false;
                    self.prefs.save();
                }
                if style::icon_button(ui, Icon::SQUARE_PEN, t.new_chat).clicked() {
                    self.start_new_chat(false);
                }
                ui.add_space(4.0);
            }
            ui.add_space(4.0);
            if self.chat.temporary {
                style::badge(ui, t.temp_chat, p.accent, p.accent_soft);
            } else if self.chat.external {
                style::badge(ui, t.channels, p.link, p.secondary);
            }
            let title = self.sessions.iter().find(|s| s.key == self.chat.key).map(|s| s.display_title()).unwrap_or_default();
            if !title.is_empty() {
                let room = (ui.available_width() - 286.0).max(60.0);
                ui.allocate_ui_with_layout(egui::vec2(room, 30.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(style::strong(title, 14.0).color(p.fg)).truncate());
                });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let open_remote = self.remote_quick.show_header_button(ui, &self.prefs.language, &self.rt, &self.state);
                if open_remote {
                    self.open_settings();
                    if let Some(win) = self.settings.as_mut() {
                        win.show_remote();
                    }
                }
                if !self.chat.external {
                    if temp_button(ui, t.temp_chat, self.chat.temporary).clicked() {
                        self.start_new_chat(!self.chat.temporary);
                    }
                    // A hairline between the chat's switch and its tools, when it has any.
                    let has_tools = self.chat.thread.context_tokens.is_some_and(|(_, w)| w > 0)
                        || self.chat.thread.items.iter().filter(|i| matches!(i, Item::User { .. })).nth(1).is_some();
                    if has_tools {
                        let (sep, _) = ui.allocate_exact_size(egui::vec2(9.0, 24.0), egui::Sense::hover());
                        ui.painter().vline(sep.center().x, (sep.top() + 5.0)..=(sep.bottom() - 5.0), Stroke::new(1.0, p.border));
                    }
                    // The context ring once there is something in it (an empty
                    // ring on a new chat says nothing).
                    if let Some((used, win)) = self.chat.thread.context_tokens.filter(|(_, win)| *win > 0) {
                        let f = used as f32 / win as f32;
                        let hover = format!("{} · {used} / {win} {}", t.context_view, t.tokens);
                        if context_chip(ui, f, &format!("{:.0}%", f * 100.0), self.context_open).on_hover_text(hover).clicked() {
                            self.context_open = !self.context_open;
                        }
                    } else if self.context_open && style::icon_button(ui, Icon::X, t.close).clicked() {
                        self.context_open = false;
                    }
                }
                self.prompt_navigator(ui);
            });
        });
        let mut cancel_goal = false;
        if let Some(g) = self.chat.goal.as_ref().filter(|g| g.status != "complete") {
            ui.add_space(4.0);
            egui::Frame::new().fill(p.accent_soft).stroke(Stroke::new(1.0, p.accent.gamma_multiply(0.28))).corner_radius(10).inner_margin(egui::Margin::symmetric(12, 6)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    icons::show(ui, Icon::TARGET, 16.0, p.accent);
                    let state = if g.status == "blocked" { format!(" ({})", t.goal_blocked) } else { String::new() };
                    let label = g.label().chars().take(90).collect::<String>();
                    ui.label(RichText::new(format!("{}: {label}{state}", t.goal)).size(13.0)).on_hover_text(&g.objective);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::pill_with(ui, Some(Icon::X), t.cancel_goal, false, false).clicked() {
                            cancel_goal = true;
                        }
                    });
                });
            });
        }
        if cancel_goal {
            self.chat.goal = None;
            self.run_command("/cancel_goal");
        }
        if self.chat.temporary && !self.is_empty_chat() {
            ui.label(RichText::new(t.temp_chat_banner).size(12.5).color(p.warn));
        }
        if self.chat.external {
            ui.label(RichText::new(t.read_only_channel).size(12.5).color(p.muted_fg));
        }
    }

    /// Ctrl+V in the chat: a picture on the clipboard (a screenshot, "Copy
    /// image") becomes a PNG attachment, files copied in Explorer become
    /// attachments. Text is pasted by the text field itself.
    fn paste_into_chat(&mut self, ctx: &egui::Context) {
        let done: Vec<Result<String, String>> = std::mem::take(&mut *self.pasted.lock().unwrap());
        for r in done {
            match r {
                Ok(path) => self.attachments.push(path),
                Err(e) => self.talk.error = Some(format!("{}: {e}", self.t().paste_failed)),
            }
        }
        let keys = crate::platform::paste_keys_pressed(&mut self.paste_down);
        let in_chat = self.page.is_none() && self.settings.is_none() && !self.chat.external;
        // Not while another field (search, rename …) has the keyboard.
        let ours = self.composer_focused || ctx.memory(|m| m.focused().is_none());
        if !in_chat || !ours {
            return;
        }
        let (images, text) = ctx.input(|i| {
            let images: Vec<Arc<egui::ColorImage>> = i.events.iter().filter_map(|e| if let egui::Event::PasteImage(img) = e { Some(img.clone()) } else { None }).collect();
            (images, i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))))
        });
        for (n, image) in images.into_iter().enumerate() {
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let path = punibot_core::config::data_dir().join("media").join("pasted").join(format!("pasted-{stamp}-{n}.png"));
            let (sink, ctx) = (self.pasted.clone(), ctx.clone());
            let _ = std::thread::Builder::new().name("puni-paste".into()).spawn(move || {
                let r = crate::platform::save_png(&path, &image).map(|()| punibot_core::workspaces::clean_win_path(&path));
                sink.lock().unwrap().push(r);
                ctx.request_repaint();
            });
            self.focus_composer = true;
        }
        // The keys are Windows' own: only when this window has them.
        if keys && !text && ctx.input(|i| i.focused) {
            let files = crate::platform::clipboard_files();
            if !files.is_empty() {
                for f in files {
                    if !self.attachments.contains(&f) {
                        self.attachments.push(f);
                    }
                }
                self.focus_composer = true;
            }
        }
    }

    /// The model: an outlined pill in the composer; its menu lists the models
    /// of every provider that is set up (`model_menu`).
    fn model_picker(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let label = self.models.label(self.chat.preset.as_deref(), t);
        let label: String = if label.chars().count() > 28 { format!("{}…", label.chars().take(27).collect::<String>()) } else { label };
        let tip = match self.models.provider_of(self.chat.preset.as_deref()) {
            Some(provider) => format!("{} · {provider}", t.model),
            None => t.model.to_string(),
        };
        let resp = style::pill_with(ui, Some(Icon::CPU), &label, false, true).on_hover_text(tip);
        let align = self.composer_menu_align();
        let mut picked = None;
        let shown = egui::Popup::menu(&resp).align(align).gap(6.0).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            picked = self.models.show(ui, self.chat.preset.as_deref(), &self.rt, &self.state, t);
        });
        if shown.is_none() {
            self.models.closed();
        }
        match picked {
            Some(crate::model_menu::Pick::Model(name)) => self.choose_model(&name, None),
            Some(crate::model_menu::Pick::New { provider, model }) => self.choose_model(&model, Some(&provider)),
            Some(crate::model_menu::Pick::Manage) => {
                self.open_settings();
                if let Some(s) = self.settings.as_mut() {
                    s.show_tab_named("providers");
                }
            }
            None => {}
        }
    }

    /// How hard the chat's model thinks: a pill beside the model's, for models
    /// that take a thinking level. "Auto" is the model's own setting; a level
    /// picked here belongs to this chat and applies from the next message.
    fn effort_picker(&mut self, ui: &mut egui::Ui) {
        if self.chat.external {
            return;
        }
        let t = self.t();
        let vi = self.prefs.language.is_vi();
        let (levels, own) = self.models.efforts(self.chat.preset.as_deref());
        if levels.is_empty() {
            return;
        }
        let levels: Vec<&'static str> = levels.to_vec();
        let own = own.map(str::to_string);
        let shown = self.chat.effort.as_deref().and_then(|e| punibot_core::effort::fit(e, &levels));
        let label = match shown {
            Some(l) => format!("{}: {}", t.thinking, punibot_core::effort::label(l, vi)),
            None => t.thinking.to_string(),
        };
        let label = if ui.available_width() < 300.0 { String::new() } else { label };
        let mut tip = t.effort_tip.to_string();
        if self.running.contains(&self.chat.chat_id) {
            tip = format!("{tip}\n{}", t.effort_next_turn);
        }
        let resp = style::pill_with(ui, Some(Icon::LIGHTBULB), &label, false, true).on_hover_text(tip);
        let mut cur = shown.map(str::to_string);
        let before = cur.clone();
        egui::Popup::menu(&resp).align(self.composer_menu_align()).gap(6.0).show(|ui| {
            ui.set_min_width(230.0);
            ui.set_max_width(280.0);
            ui.label(RichText::new(t.effort_menu_title).size(11.5).color(style::palette(ui).muted_fg));
            ui.add_space(2.0);
            let own_label = own.as_deref().map(|e| punibot_core::effort::label(e, vi).to_string()).unwrap_or_else(|| t.effort_model_default.to_string());
            if style::menu_value(ui, &mut cur, None, t.effort_auto_of.replace("{e}", &own_label)).clicked() {
                ui.close();
            }
            style::menu_separator(ui);
            for l in &levels {
                if style::menu_value(ui, &mut cur, Some(l.to_string()), punibot_core::effort::menu_label(l, vi)).clicked() {
                    ui.close();
                }
            }
        });
        if cur != before {
            punibot_core::effort::set(&self.state, &self.chat.key, cur.as_deref());
            self.chat.effort = cur;
            self.focus_composer = true;
        }
    }

    /// A model picked under the composer (`new_of`: a model of that provider's
    /// list, added first): this chat runs on it, and it becomes the main model,
    /// for new chats and for helpers that are not told otherwise.
    fn choose_model(&mut self, name_or_model: &str, new_of: Option<&str>) {
        let name = self.rt.block_on(async {
            let mut c = self.state.config.write().await;
            let name = match new_of {
                Some(provider) => punibot_core::config::add_model(&mut c, provider, name_or_model),
                None => name_or_model.to_string(),
            };
            if punibot_core::config::set_main_model(&mut c, &name) {
                let _ = punibot_core::config::save_config(&c);
            }
            name
        });
        self.chat.preset = Some(name);
        self.reload_presets();
        // Not only with the next message: `/compact`, the context window and turns
        // that begin on their own go by it too. (The event that comes back says
        // what stands here already.)
        punibot_core::chat_model::set(&self.state, &self.chat.key, self.chat.preset.as_deref());
    }

    /// Where the menus of the row under the composer open: under it on the
    /// home screen (the composer sits mid-window there), above it in a chat.
    fn composer_menu_align(&self) -> egui::RectAlign {
        if self.is_empty_chat() { egui::RectAlign::BOTTOM_START } else { egui::RectAlign::TOP_START }
    }

    fn is_empty_chat(&self) -> bool {
        self.chat.thread.items.is_empty() && self.chat.thread.queued.is_empty() && !self.running.contains(&self.chat.chat_id)
    }

    /// The home screen of a new chat: greeting, composer, four starter
    /// cards and the last few chats.
    fn empty_view(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = *style::palette(ui);
        let full = ui.max_rect();
        let width = (ui.available_width() - 32.0).min(760.0);
        let recent: Vec<SessionSummary> = self
            .sessions
            .iter()
            .filter(|s| s.key.starts_with(LOCAL_SESSION_PREFIX) && !s.archived && s.key != self.chat.key)
            .take(3)
            .cloned()
            .collect();
        let cols = if width >= 500.0 { 2 } else { 1 };
        let gap = 10.0;
        let ch = 64.0;
        let rows = (4 + cols - 1) / cols;
        let content_h = 330.0 + (ch + gap) * rows as f32 + if recent.is_empty() { 0.0 } else { 44.0 + 40.0 * recent.len() as f32 };
        let top_pad = ((full.height() - content_h) * 0.42).max(16.0);
        let mut open: Option<SessionSummary> = None;
        egui::ScrollArea::vertical().id_salt("home").auto_shrink([false, false]).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.set_max_width(width);
                ui.add_space(top_pad);
                ui.add(egui::Label::new(style::display_text(t.hero_greeting, if width >= 600.0 { 30.0 } else { 24.0 }).color(p.fg)).wrap());
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(t.hero_subtitle).size(14.5).color(p.muted_fg)).wrap());

                if self.chat.temporary {
                    ui.add_space(12.0);
                    style::badge(ui, t.temp_chat, p.accent, p.accent_soft);
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(t.temp_chat_banner).size(12.5).color(p.muted_fg)).wrap());
                }

                ui.add_space(24.0);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    self.composer(ui);
                });

                // Starter cards: a 2×2 grid of horizontal action tiles.
                ui.add_space(14.0);
                let dark = ui.visuals().dark_mode;
                let prompts = [
                    (Icon::FOLDER, t.prompt_1_label, t.prompt_1_text, p.accent, p.accent_soft),
                    (
                        Icon::TERMINAL,
                        t.prompt_2_label,
                        t.prompt_2_text,
                        if dark { Color32::from_rgb(0xA5, 0xB4, 0xFC) } else { Color32::from_rgb(0x4F, 0x46, 0xE5) },
                        if dark { Color32::from_rgb(0x28, 0x26, 0x42) } else { Color32::from_rgb(0xEE, 0xF2, 0xFF) },
                    ),
                    (
                        Icon::WEB_SEARCH,
                        t.prompt_3_label,
                        t.prompt_3_text,
                        if dark { Color32::from_rgb(0x5E, 0xEA, 0xD4) } else { Color32::from_rgb(0x0D, 0x94, 0x88) },
                        if dark { Color32::from_rgb(0x1D, 0x35, 0x33) } else { Color32::from_rgb(0xE6, 0xF7, 0xF5) },
                    ),
                    (
                        Icon::CLOCK,
                        t.prompt_4_label,
                        t.prompt_4_text,
                        if dark { Color32::from_rgb(0xFC, 0xD3, 0x4D) } else { Color32::from_rgb(0xD9, 0x77, 0x06) },
                        if dark { Color32::from_rgb(0x3B, 0x2F, 0x1A) } else { Color32::from_rgb(0xFE, 0xF3, 0xE2) },
                    ),
                ];
                let cw = ((width - gap * (cols - 1) as f32) / cols as f32).floor();
                let mut picked: Option<&'static str> = None;
                // The cards arrive one after another (65 ms apart, each in 260 ms,
                // 8 points from above), once per visit of the home screen; not
                // when it was opened from the keyboard, and not with animations off.
                let now = ui.input(|i| i.time);
                let by_key = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { pressed: true, .. })));
                let since = *self.home_since.get_or_insert(if by_key || !style::motion() { now - 10.0 } else { now });
                for (r, row) in prompts.chunks(cols).enumerate() {
                    let (line, _) = ui.allocate_exact_size(egui::vec2(width, ch), egui::Sense::hover());
                    for (i, (ic, label, text, icon_fg, badge_bg)) in row.iter().enumerate() {
                        let spot = egui::Rect::from_min_size(egui::pos2(line.left() + (cw + gap) * i as f32, line.top()), egui::vec2(cw, ch));
                        let resp = ui.interact(spot, ui.make_persistent_id(("starter", r, i)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                        let ht = style::hover_t(ui, &resp);
                        let k = (((now - since) as f32 - 0.08 - (r * cols + i) as f32 * 0.065) / 0.26).clamp(0.0, 1.0);
                        let e = egui::emath::easing::cubic_out(k);
                        if k < 1.0 {
                            ui.ctx().request_repaint();
                        }
                        let lift = if style::motion() { -1.5 * ht } else { 0.0 };
                        let rect = spot.translate(egui::vec2(0.0, -8.0 * (1.0 - e) + lift));
                        let mut painter = ui.painter().clone();
                        painter.set_opacity(e);
                        if !dark {
                            painter.rect_filled(
                                rect.translate(egui::vec2(0.0, 1.5 + ht)),
                                14.0,
                                Color32::from_rgba_unmultiplied(0, 0, 0, (7.0 + 9.0 * ht) as u8),
                            );
                        }
                        let fill = if dark {
                            style::mix(style::mix(p.sidebar, p.card, 0.55), style::mix(p.card, p.secondary, 0.5), ht)
                        } else {
                            style::mix(style::mix(p.card, p.sidebar, 0.35), p.card, ht)
                        };
                        painter.rect_filled(rect, 14.0, fill);
                        painter.rect_stroke(
                            rect,
                            14.0,
                            Stroke::new(1.0, style::mix(p.border, style::mix(p.border_strong, p.accent, 0.45), ht)),
                            egui::StrokeKind::Inside,
                        );
                        let badge = egui::Rect::from_center_size(egui::pos2(rect.left() + 14.0 + 18.0, rect.center().y), egui::vec2(36.0, 36.0));
                        painter.rect_filled(badge, 10.0, style::mix(*badge_bg, *icon_fg, ht * 0.08));
                        icons::paint(&painter, egui::Rect::from_center_size(badge.center(), egui::vec2(18.0, 18.0)), *ic, *icon_fg);
                        let tx = rect.left() + 62.0;
                        let text_w = (cw - 92.0).max(40.0);
                        let mut title = egui::text::LayoutJob::simple_singleline((*label).to_string(), egui::FontId::new(13.5, style::sb()), p.fg);
                        title.wrap = egui::text::TextWrapping { max_width: text_w, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                        let tg = painter.layout_job(title);
                        painter.galley(egui::pos2(tx, rect.top() + 13.0), tg, p.fg);
                        let mut desc = egui::text::LayoutJob::simple_singleline((*text).to_string(), egui::FontId::proportional(12.0), p.muted_fg);
                        desc.wrap = egui::text::TextWrapping { max_width: text_w, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                        let dg = painter.layout_job(desc);
                        painter.galley(egui::pos2(tx, rect.top() + 34.0), dg, p.muted_fg);
                        style::paint_chevron(&painter, egui::pos2(rect.right() - 16.0 + 2.0 * ht, rect.center().y), 13.0, 0.0, style::mix(p.border_strong, p.accent, ht));
                        if resp.clicked() {
                            picked = Some(*text);
                        }
                    }
                    ui.add_space(gap - ui.spacing().item_spacing.y);
                }
                if let Some(prompt) = picked {
                    self.composer = prompt.to_string();
                    self.focus_composer = true;
                }

                // The last few chats, to pick up where the user left off.
                if !recent.is_empty() {
                    ui.add_space(14.0);
                    let (head, _) = ui.allocate_exact_size(egui::vec2(width, 24.0), egui::Sense::hover());
                    ui.painter().text(head.left_center() + egui::vec2(4.0, 0.0), egui::Align2::LEFT_CENTER, t.recent_chats, egui::FontId::new(12.5, style::sb()), p.muted_fg);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (i, s) in recent.iter().enumerate() {
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 40.0), egui::Sense::click());
                        let ht = style::hover_t(ui, &resp);
                        if i > 0 {
                            ui.painter().hline(rect.x_range().shrink(4.0), rect.top(), Stroke::new(1.0, p.border));
                        }
                        if ht > 0.0 {
                            ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), 10.0, style::mix(Color32::TRANSPARENT, p.sidebar_hover, ht));
                        }
                        let y = rect.center().y;
                        icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 18.0, y), egui::vec2(16.0, 16.0)), Icon::MESSAGE, p.muted_fg);
                        let mut job = egui::text::LayoutJob::simple_singleline(s.display_title(), egui::FontId::proportional(14.0), p.body);
                        job.wrap = egui::text::TextWrapping { max_width: (width - 80.0).max(40.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                        let galley = ui.painter().layout_job(job);
                        ui.painter().galley(egui::pos2(rect.left() + 38.0, y - galley.size().y / 2.0), galley, p.body);
                        style::paint_chevron(ui.painter(), egui::pos2(rect.right() - 16.0, y), 14.0, 0.0, style::mix(p.sidebar_muted, p.fg, ht));
                        if resp.clicked() {
                            open = Some(s.clone());
                        }
                    }
                }
                ui.add_space(24.0);
            });
        });
        if let Some(s) = open {
            self.open_session(&s);
        }
    }

    fn ensure_thread_cache(&mut self) {
        // A reloaded thread may come back with the same revision number (it
        // counts events, and at most 600 are loaded): the length must match too.
        if self.thread_cache.key == self.chat.key && self.thread_cache.revision == self.chat.thread.revision && self.thread_cache.runs.len() == self.chat.thread.items.len() {
            return;
        }
        let items = &self.chat.thread.items;
        let len = items.len();
        self.thread_cache.key = self.chat.key.clone();
        self.thread_cache.revision = self.chat.thread.revision;

        // Start time of the user message after each item (for "fork from here").
        self.thread_cache.next_user_ts.resize(len, None);
        let mut upcoming: Option<i64> = None;
        for (i, item) in items.iter().enumerate().rev() {
            self.thread_cache.next_user_ts[i] = upcoming;
            if let Item::User { created_at_ms, .. } = item {
                if *created_at_ms > 0 {
                    upcoming = Some(*created_at_ms);
                }
            }
        }

        // Runs of three or more tool steps fold into one "activity" row.
        self.thread_cache.runs.clear();
        self.thread_cache.runs.resize(len, None);
        // Steps fold into one row; what was changed (file edit cards) stays in view.
        // A thought still being written stays in view: it is what goes on now.
        let is_activity = |i: &Item| matches!(i, Item::Tool { .. } | Item::Status { .. } | Item::Reasoning { streaming: false, .. });
        let mut k = 0;
        while k < len {
            if is_activity(&items[k]) {
                let start = k;
                while k < len && is_activity(&items[k]) {
                    k += 1;
                }
                let steps = items[start..k].iter().filter(|i| matches!(i, Item::Tool { .. })).count();
                if steps >= 2 {
                    self.thread_cache.runs[start] = Some(k - start);
                }
            } else {
                k += 1;
            }
        }

        // Show PUNI label only on the first assistant block of each turn.
        self.thread_cache.assistant_header.clear();
        self.thread_cache.assistant_header.resize(len, false);
        let mut seen_assistant_in_turn = false;
        for (i, item) in items.iter().enumerate() {
            match item {
                Item::User { .. } => seen_assistant_in_turn = false,
                Item::Assistant { .. } if !seen_assistant_in_turn => {
                    self.thread_cache.assistant_header[i] = true;
                    seen_assistant_in_turn = true;
                }
                _ => {}
            }
        }
    }

    fn thread_view(&mut self, ui: &mut egui::Ui) {
        self.home_since = None;
        let t = self.t();
        let p = *style::palette(ui);
        let running = self.running.contains(&self.chat.chat_id);
        let show_reasoning = self.prefs.show_reasoning;
        let mut open_settings = false;
        let mut action: Option<ItemAction> = None;
        let mut copied_idx: Option<usize> = None;
        let mut resume = false;
        let mut show_older = false;
        let hovered_prev = self.hover_item;
        let mut hovered_now: Option<usize> = None;
        let editable = !self.chat.external && !self.chat.temporary;
        // The card above the composer says what is going on then.
        let waits = docks::need(&self.chat.chat_id).is_some();
        let undecided = self.undecided_plan().is_some();

        if let Some((_, at)) = self.copied_feedback {
            if at.elapsed() > std::time::Duration::from_millis(1500) {
                self.copied_feedback = None;
            } else {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
            }
        }

        self.ensure_thread_cache();
        let items_len = self.chat.thread.items.len();
        let scroll_target = self.scroll_to_item.take();
        let frames = if self.drawn.0 == self.chat.key { self.drawn.1.saturating_add(1) } else { 0 };
        self.drawn = (self.chat.key.clone(), frames);
        if frames < 3 && scroll_target.is_some() {
            // Tables and code know their height only after they were drawn once:
            // in a chat that has just been opened, aim again.
            self.scroll_to_item = scroll_target;
            ui.ctx().request_repaint();
        }
        if frames == 0 {
            // Another chat: nothing of the last one's view carries over, and it
            // opens at its end (a fresh scroll state sticks to the end).
            self.visit = self.visit.wrapping_add(1);
            self.detached = None;
            self.thread_from_end = 0.0;
            self.thread_overflows = false;
            self.prompt_cursor = None;
            self.todos_scrolled = false;
            self.middle_scroll.cancel();
            self.thread_rect = egui::Rect::NOTHING;
        }
        // Keys scroll the thread when no field has the keyboard (egui's
        // scroll area has none of its own): a page, a line, to the top, to the end.
        let free = !ui.ctx().memory(|m| m.focused().is_some());
        let key = |k: Key| free && ui.input(|i| i.key_pressed(k) && i.modifiers.is_none());
        let page = (ui.available_height() * 0.85).max(80.0);
        let nudge = if key(Key::PageUp) { page } else if key(Key::ArrowUp) { 48.0 } else if key(Key::PageDown) { -page } else if key(Key::ArrowDown) { -48.0 } else { 0.0 };
        let to_top = key(Key::Home);
        if key(Key::End) {
            self.middle_scroll.cancel();
            self.scroll_to_end = true;
            self.detached = None;
        }
        let to_end = std::mem::take(&mut self.scroll_to_end);
        let logo_id = self.logo.as_ref().map(|tex| tex.id());
        let steps_tr = crate::steps::StepsTr::get(&self.prefs.language);
        let now = ui.input(|i| i.time);
        let motion = style::motion();
        // Items that arrive while the chat is open fade in; those there when it
        // was opened do not.
        if self.appear.0 != self.chat.key {
            self.appear = (self.chat.key.clone(), items_len, HashMap::new());
            // What is already there is shown whole; only new words flow in.
            self.reveal.clear();
            for item in &self.chat.thread.items {
                if let Item::Assistant { stream_id, text, streaming: true } = item {
                    self.reveal.insert(stream_id.clone(), (text.chars().count() as f32, now));
                }
            }
        } else if items_len > self.appear.1 {
            if motion {
                for i in self.appear.1..items_len {
                    self.appear.2.insert(i, now);
                }
            }
            self.appear.1 = items_len;
        } else if items_len < self.appear.1 {
            self.appear.1 = items_len;
            self.appear.2.retain(|i, _| *i < items_len);
        }
        let mut moving = false;
        let mut revealed_all: Vec<String> = Vec::new();
        let mut follow_paused = false;
        // The newest finished answer, whose buttons stay in view.
        let last_answer = if running { None } else { self.chat.thread.items.iter().rposition(|i| matches!(i, Item::Assistant { streaming: false, .. })) };
        // A hidden thought (reasoning not shown) is not news on screen: the
        // thinking row comes after half a second of it as of anything else.
        let hidden_thought = !show_reasoning && matches!(self.chat.thread.items.last(), Some(Item::Reasoning { streaming: true, .. }));
        if self.quiet.0 != self.chat.thread.revision {
            if !hidden_thought {
                self.quiet.1 = now;
            }
            self.quiet.0 = self.chat.thread.revision;
        }
        // "Thinking" at the end of the thread, with how long the turn has
        // worked: only where nothing else shows the work (no words flowing,
        // no step turning, no card waiting), and only after half a second of
        // quiet, so a quick reply never flashes it.
        let last = self.chat.thread.items.last();
        let flowing = matches!(last, Some(Item::Assistant { streaming: true, text, .. }) if !text.is_empty());
        let empty_stream = matches!(last, Some(Item::Assistant { streaming: true, text, .. }) if text.is_empty());
        let stepping = self.chat.thread.items.iter().rev().take_while(|i| !matches!(i, Item::User { .. })).any(|i| matches!(i, Item::Tool { status: ToolStatus::Running, .. }));
        let quiet_for = now - self.quiet.1;
        // A thought on screen says "Đang suy nghĩ" itself.
        let pondering = show_reasoning && matches!(last, Some(Item::Reasoning { streaming: true, .. }));
        let show_thinking = running && !waits && !undecided && !flowing && !empty_stream && !stepping && !pondering && quiet_for >= 0.5;
        if running && quiet_for < 0.5 {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(0.5 - quiet_for));
        }
        if let Some(clock) = self.running.0.get_mut(&self.chat.chat_id) {
            clock.set_waiting(waits || undecided);
        }
        let worked = self.running.0.get(&self.chat.chat_id).map(RunClock::elapsed);
        let thinking_detail = worked.filter(|d| d.as_secs() >= 2).map(|d| elapsed_label(t, d));
        if let (true, Some(d)) = (show_thinking, worked) {
            style::repaint_next_second(ui.ctx(), d);
        }
        // Scrolling up, by wheel, touchpad, touch swipe, middle-mouse, or key,
        // leaves the end: the chat stops following it until the user is back at
        // the bottom.
        let viewport = if self.thread_rect.is_positive() { self.thread_rect } else { ui.max_rect() };
        let mid_delta = self.middle_scroll.update(ui.ctx(), viewport);
        let mid_active = self.middle_scroll.active();
        let over = ui.rect_contains_pointer(viewport);
        let scroll_up_wheel = over
            && ui.input(|i| {
                i.smooth_scroll_delta().y > 0.0
                    || i.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { delta, .. } if delta.y > 0.0))
            });
        let scroll_down_wheel = over
            && ui.input(|i| {
                i.smooth_scroll_delta().y < 0.0
                    || i.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { delta, .. } if delta.y < 0.0))
            });
        let touch_active = ui.input(|i| {
            i.any_touches()
                || i.events.iter().any(|e| {
                    matches!(e, egui::Event::Touch { phase: egui::TouchPhase::Start | egui::TouchPhase::Move, .. })
                })
        });
        let pointer_down = ui.input(|i| i.pointer.any_down());
        let mid_up = mid_delta > 0.0;
        let mid_down = mid_delta < 0.0;
        let up_keys = nudge > 0.0 || to_top;
        let down_keys = nudge < 0.0;
        if scroll_up_wheel || up_keys || mid_up || (over && touch_active && ui.input(|i| i.pointer.delta().y > 1.5)) {
            self.detached.get_or_insert(Detach { at: items_len, left: to_top || mid_up });
        } else if let Some(d) = self.detached {
            // Back at the end after having left it, or a scroll down there,
            // follows again; so does a thread that fits its view.
            if !mid_active && !touch_active && !ui.input(|i| i.pointer.primary_down()) {
                let back = self.thread_from_end <= 16.0 && (d.left || scroll_down_wheel || down_keys || mid_down);
                if back || !self.thread_overflows {
                    self.detached = None;
                }
            }
        }
        let is_scrolling = mid_active
            || touch_active
            || scroll_up_wheel
            || scroll_down_wheel
            || ui.input(|i| i.pointer.any_down() && i.pointer.delta().y.abs() > 0.5);
        let user_scrolling = mid_active || touch_active || pointer_down || scroll_up_wheel || scroll_down_wheel || nudge != 0.0;

        // Following the end: the view glides there (a time constant of 90 ms)
        // only when streaming/aiming and no user scroll input is active, so
        // egui's native axis physics and touch drag-scroll run unimpeded.
        let prev_offset = self.follow.0;
        let following = self.detached.is_none() && scroll_target.is_none();
        let glide = following && frames >= 3 && motion && !user_scrolling && (self.follow.1 - self.follow.0) > 1.0 && (running || now < self.aim_until);
        if scroll_target.is_some() || to_end {
            self.aim_until = now + 0.35;
        }
        let mut area = egui::ScrollArea::vertical().id_salt(("thread", self.chat.key.clone(), self.visit)).auto_shrink([false, false]);
        if glide {
            let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.05);
            let (shown, end) = self.follow;
            let next = shown + (end - shown) * (1.0 - (-dt / 0.09).exp());
            let next = if (end - next).abs() < 0.5 { end } else { next };
            if next != end {
                ui.ctx().request_repaint();
            }
            self.follow.0 = next;
            area = area.vertical_scroll_offset(next);
        } else {
            area = area.stick_to_bottom(following).animated(motion);
        }
        if to_top {
            area = area.vertical_scroll_offset(0.0);
        }
        let chat_key = self.chat.key.clone();
        let out = area.show(ui, |ui| {
                let width = (ui.available_width() - 32.0).clamp(0.0, 760.0);
                if mid_delta != 0.0 {
                    ui.scroll_with_delta_animation(egui::vec2(0.0, mid_delta), egui::style::ScrollAnimation::none());
                }
                if nudge != 0.0 {
                    ui.scroll_with_delta_animation(
                        egui::vec2(0.0, nudge),
                        if motion { egui::style::ScrollAnimation::duration(0.14) } else { egui::style::ScrollAnimation::none() },
                    );
                }
                // Folds and their open state belong to this chat.
                ui.push_id(chat_key, |ui| {
                    let avail = ui.available_width();
                    let pad = ((avail - width) * 0.5).max(0.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(pad);
                        ui.vertical(|ui| {
                            ui.set_width(width);
                            ui.set_max_width(width);
                            ui.add_space(10.0);
                        if self.chat.older {
                            show_older = ui.vertical_centered(|ui| style::pill_with(ui, Some(Icon::HISTORY), t.older_messages, true, false).clicked()).inner;
                            ui.add_space(8.0);
                        }
                        let mut idx = 0;
                        while idx < items_len {
                            if let Some(len) = self.thread_cache.runs[idx] {
                                let group = &self.chat.thread.items[idx..idx + len];
                                // Live while it is the end of a running turn (not
                                // "while a step runs", which flickers between steps).
                                // (A thought being written after it still belongs to the work.)
                                let live = running && self.chat.thread.items[idx + len..].iter().all(|i| matches!(i, Item::Reasoning { streaming: true, .. }));
                                let count = |s: ToolStatus| group.iter().filter(|i| matches!(i, Item::Tool { status, .. } if *status == s)).count();
                                // What the owner's rules stopped has not run, and nothing went wrong.
                                let (failed, stopped) = (count(ToolStatus::Error), count(ToolStatus::Stopped));
                                let names: Vec<&str> = group.iter().filter_map(|i| if let Item::Tool { name, .. } = i { Some(name.as_str()) } else { None }).collect();
                                let ran: Vec<&str> = group.iter().filter_map(|i| if let Item::Tool { name, status, .. } = i { (*status != ToolStatus::Stopped).then_some(name.as_str()) } else { None }).collect();
                                let all_stopped = !live && ran.is_empty();
                                let mut badges: Vec<(String, Color32, Color32)> = Vec::new();
                                if stopped > 0 && !all_stopped {
                                    badges.push((t.activity_stopped.replace("{n}", &stopped.to_string()), p.warn, p.warn.gamma_multiply(0.14)));
                                }
                                if failed > 0 {
                                    badges.push((t.activity_failed.replace("{n}", &failed.to_string()), p.danger, p.danger_bg));
                                }
                                // From the first step's start to the last one's end.
                                let first = group.iter().find_map(|i| if let Item::Tool { started_ms, .. } = i { Some(*started_ms) } else { None }).unwrap_or(0);
                                let last_end = group.iter().filter_map(|i| if let Item::Tool { ended_ms, .. } = i { Some(*ended_ms) } else { None }).max().unwrap_or(0);
                                let span_ms = if live && first > 0 { chrono::Utc::now().timestamp_millis() - first } else if first > 0 && last_end >= first { last_end - first } else { 0 };
                                let took = (span_ms >= 2_000).then(|| elapsed_label(t, std::time::Duration::from_millis(span_ms as u64)));
                                if live && span_ms >= 1_000 {
                                    style::repaint_next_second(ui.ctx(), std::time::Duration::from_millis(span_ms as u64));
                                }
                                // Working: the newest step in plain words, with the
                                // passing light. Done: one sentence of what was done.
                                // The light passes only while a step runs; while the model
                                // thinks between steps the words stand (the thinking row
                                // below moves then), so the text changes only when a new
                                // step starts or the group closes.
                                let title = if live {
                                    let newest = group.iter().rev().find_map(|i| if let Item::Tool { name, hint, .. } = i { Some(crate::steps::describe(name, hint, steps_tr)) } else { None });
                                    let words = newest.map(|s| if s.target.is_empty() { s.verb } else { format!("{} · {}", s.verb, s.target) }).unwrap_or_default();
                                    if group.iter().any(|i| matches!(i, Item::Tool { status: ToolStatus::Running, .. })) {
                                        let (job, next) = style::shimmer_job(ui, &words, egui::FontId::proportional(13.0), p.muted_fg, p.fg);
                                        ui.ctx().request_repaint_after(next);
                                        job
                                    } else {
                                        egui::text::LayoutJob::simple_singleline(words, egui::FontId::proportional(13.0), p.muted_fg)
                                    }
                                } else {
                                    let calls = group.iter().filter_map(|i| match i {
                                        Item::Tool { name, hint, status, .. } => Some((name.as_str(), hint.as_str(), *status == ToolStatus::Done)),
                                        _ => None,
                                    });
                                    let line = crate::steps::digest(&ran, crate::steps::changed_files(calls, steps_tr), steps_tr);
                                    let line = match line.is_empty() {
                                        true if all_stopped => t.activity_all_stopped.replace("{n}", &stopped.to_string()),
                                        true => t.activity_steps.replace("{n}", &ran.len().to_string()),
                                        false => line,
                                    };
                                    egui::text::LayoutJob::simple_singleline(line, egui::FontId::proportional(13.0), p.body)
                                };
                                let tool_icons: Vec<Icon> = if all_stopped {
                                    vec![Icon::SHIELD_CHECK]
                                } else {
                                    let mut v: Vec<Icon> = Vec::new();
                                    for n in names.iter().rev() {
                                        let ic = icons::for_tool(n);
                                        if !v.contains(&ic) {
                                            v.push(ic);
                                        }
                                    }
                                    v.truncate(3);
                                    v.reverse();
                                    v
                                };
                                ui.add_space(6.0);
                                // Folded: one line says what goes on. Opening it is
                                // the user's choice, and it holds.
                                // Keyed by its first call, so it keeps its state when items move.
                                let group_key = group.iter().find_map(|i| match i {
                                    Item::Tool { id, .. } if !id.is_empty() => Some(id.clone()),
                                    _ => None,
                                });
                                let open_id = ui.scope_id().with(("activity", group_key.unwrap_or_else(|| idx.to_string())));
                                let chosen_id = open_id.with("chosen");
                                let chosen: Option<bool> = ui.data(|d| d.get_temp(chosen_id));
                                let mut fold = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), open_id, false);
                                let want = chosen.unwrap_or(false);
                                if fold.is_open() != want {
                                    fold.set_open(want);
                                }
                                let openness = fold.openness(ui.ctx());
                                let header = activity_header(ui, &tool_icons, title, &badges, took.as_deref(), openness);
                                if scroll_target.is_some_and(|at| (idx..idx + len).contains(&at)) {
                                    ui.scroll_to_rect(header.rect, Some(egui::Align::TOP));
                                }
                                if header.clicked() {
                                    let open = fold.is_open();
                                    ui.data_mut(|d| d.insert_temp(chosen_id, !open));
                                    fold.set_open(!open);
                                    // Reading what was just opened: the chat stops following the end.
                                    if !open && running {
                                        follow_paused = true;
                                    }
                                }
                                fold.show_body_unindented(ui, |ui| {
                                    for (k, item) in group.iter().enumerate() {
                                        ui.push_id(("activity-item", idx, k), |ui| {
                                            let _ = draw_item(ui, item, false, logo_id, &mut self.md_cache, t, steps_tr, show_reasoning, &mut open_settings);
                                        });
                                    }
                                });
                                idx += len;
                                continue;
                            }
                            let item = &self.chat.thread.items[idx];
                            // An answer being streamed shows as far as the reveal has come.
                            // Half-written markdown at its end (an open `**`, a link
                            // without its address, a table without its rule) is held
                            // back or closed, so nothing flashes raw and then jumps.
                            let shown: Option<Item> = match item {
                                Item::Assistant { stream_id, text, streaming } if motion && !stream_id.is_empty() && (*streaming || self.reveal.contains_key(stream_id)) => {
                                    let entry = self.reveal.entry(stream_id.clone()).or_insert((0.0, now));
                                    let (cut, more) = reveal_cut(entry, text, *streaming, now);
                                    moving |= more;
                                    if !more && !*streaming {
                                        revealed_all.push(stream_id.clone());
                                    }
                                    (cut < text.len() || *streaming).then(|| Item::Assistant { stream_id: stream_id.clone(), text: crate::md_tail::steady(&text[..cut]).into_owned(), streaming: true })
                                }
                                Item::Assistant { stream_id, text, streaming: true } => Some(Item::Assistant { stream_id: stream_id.clone(), text: crate::md_tail::steady(text).into_owned(), streaming: true }),
                                _ => None,
                            };
                            let item = shown.as_ref().unwrap_or(item);
                            let fade = self.appear.2.get(&idx).map(|at| ((now - at) / APPEAR_SECS) as f32);
                            if let Some(k) = fade {
                                if k >= 1.0 {
                                    self.appear.2.remove(&idx);
                                } else {
                                    moving = true;
                                }
                            }
                            let show_brand = self.thread_cache.assistant_header[idx];
                            let next_ts = self.thread_cache.next_user_ts[idx];
                            let is_copied = self.copied_feedback.is_some_and(|(ci, _)| ci == idx);
                            let is_user = matches!(item, Item::User { .. });
                            let has_actions = is_user || matches!(item, Item::Assistant { streaming: false, .. });
                            ui.push_id(idx, |ui| {
                                let row_left = ui.cursor().left();
                                let row_width = ui.available_width();
                                let rect = ui
                                    .scope(|ui| {
                                        if let Some(k) = fade.filter(|k| *k < 1.0) {
                                            // Ease out: quick at first, settling at the end.
                                            ui.multiply_opacity(1.0 - (1.0 - k.max(0.0)).powi(3));
                                        }
                                        let user_bubble_rect = draw_item(ui, item, show_brand, logo_id, &mut self.md_cache, t, steps_tr, show_reasoning, &mut open_settings);
                                        if is_user {
                                            // Inline to the left of the bubble with zero vertical space added.
                                            let shown = style::eased_bool(ui.ctx(), ui.scope_id().with("actions"), hovered_prev == Some(idx) || is_copied, 0.14);
                                            if shown > 0.01 {
                                                if let Some(brect) = user_bubble_rect {
                                                    let fits_left = brect.left() - row_left >= 80.0;
                                                    let bar_rect = if fits_left {
                                                        egui::Rect::from_min_max(
                                                            egui::pos2(row_left, brect.center().y - 13.0),
                                                            egui::pos2(brect.left() - 6.0, brect.center().y + 13.0),
                                                        )
                                                    } else {
                                                        let left = brect.left() + 4.0;
                                                        let right = (brect.right() - 4.0).max(left);
                                                        let top = (brect.bottom() - 26.0).max(brect.top());
                                                        egui::Rect::from_min_max(
                                                            egui::pos2(left, top),
                                                            egui::pos2(right, (top + 26.0).min(brect.bottom())),
                                                        )
                                                    };
                                                    // Use new_child (not scope_builder) so egui's TopDown advance_after_rects
                                                    // never rewinds or shifts the parent cursor.
                                                    let mut bar_ui = ui.new_child(
                                                        egui::UiBuilder::new()
                                                            .id_salt("user-actions")
                                                            .max_rect(bar_rect)
                                                            .layout(egui::Layout::right_to_left(egui::Align::Center)),
                                                    );
                                                    bar_ui.multiply_opacity(shown);
                                                    bar_ui.spacing_mut().item_spacing.x = 2.0;
                                                    if !fits_left {
                                                        let bg_w = if is_copied {
                                                            76.0_f32.min(bar_rect.width())
                                                        } else {
                                                            let mut n = 1;
                                                            if editable && !running {
                                                                if let Item::User { created_at_ms, .. } = item {
                                                                    if *created_at_ms > 0 {
                                                                        n += 1;
                                                                    }
                                                                }
                                                                n += 1;
                                                            }
                                                            (n as f32 * 26.0 + 4.0).min(bar_rect.width())
                                                        };
                                                        let bg_rect = egui::Rect::from_min_max(egui::pos2(bar_rect.right() - bg_w, bar_rect.top()), bar_rect.max);
                                                        bar_ui.painter().rect_filled(bg_rect, 8.0, p.card.gamma_multiply(0.92));
                                                    }
                                                    if is_copied {
                                                        bar_ui.add(egui::Label::new(RichText::new(t.copied).size(11.5).color(p.ok)).selectable(false));
                                                        icons::show(&mut bar_ui, Icon::CHECK, 14.0, p.ok);
                                                    } else {
                                                        if style::icon_button_sized(&mut bar_ui, Icon::COPY, t.copy, 24.0, false).clicked() {
                                                            action = Some(ItemAction::Copy(item.text().to_string()));
                                                            copied_idx = Some(idx);
                                                        }
                                                        if editable && !running {
                                                            if let Item::User { text, attachments, created_at_ms } = item {
                                                                if *created_at_ms > 0 && style::icon_button_sized(&mut bar_ui, Icon::PENCIL, t.edit_resend, 24.0, false).clicked() {
                                                                    action = Some(ItemAction::Edit(text.clone(), attachments.clone(), *created_at_ms));
                                                                }
                                                            }
                                                            if style::icon_button_sized(&mut bar_ui, Icon::FORK, t.fork_here, 24.0, false).clicked() {
                                                                action = Some(ItemAction::Fork(next_ts));
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        } else if has_actions {
                                            // Pre-allocate the fixed 26px bar unconditionally so layout never shifts on hover.
                                            // Under the newest answer the buttons stay visible, dimmed, so they are easy to find.
                                            ui.add_space(4.0);
                                            let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 26.0), egui::Sense::hover());
                                            let newest = Some(idx) == last_answer;
                                            let shown = style::eased_bool(ui.ctx(), ui.scope_id().with("actions"), hovered_prev == Some(idx) || is_copied, 0.14);
                                            let alpha = if newest { 0.55 + 0.45 * shown } else { shown };
                                            if alpha > 0.01 {
                                                // Use new_child so buttons stay strictly inside bar_rect with 0.000px layout shift.
                                                let mut bar_ui = ui.new_child(
                                                    egui::UiBuilder::new()
                                                        .id_salt("assistant-actions")
                                                        .max_rect(bar_rect)
                                                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                                                );
                                                bar_ui.multiply_opacity(alpha);
                                                bar_ui.spacing_mut().item_spacing.x = 2.0;
                                                if is_copied {
                                                    icons::show(&mut bar_ui, Icon::CHECK, 14.0, p.ok);
                                                    bar_ui.add(egui::Label::new(RichText::new(t.copied).size(11.5).color(p.ok)).selectable(false));
                                                    bar_ui.add_space(4.0);
                                                } else if style::icon_button_sized(&mut bar_ui, Icon::COPY, t.copy, 24.0, false).clicked() {
                                                    action = Some(ItemAction::Copy(shown_words(item.text()).into_owned()));
                                                    copied_idx = Some(idx);
                                                }
                                                if !is_copied {
                                                    let speaking = self.talk.speaking();
                                                    let (icon, tip) = if speaking { (Icon::SPEAKER_SLASH, t.stop_speaking) } else { (Icon::SPEAKER_HIGH, t.read_aloud) };
                                                    if style::icon_button_sized(&mut bar_ui, icon, tip, 24.0, false).clicked() {
                                                        action = Some(ItemAction::Speak(item.text().to_string()));
                                                    }
                                                }
                                                if editable && !running && style::icon_button_sized(&mut bar_ui, Icon::FORK, t.fork_here, 24.0, false).clicked() {
                                                    action = Some(ItemAction::Fork(next_ts));
                                                }
                                            }
                                        }
                                    })
                                    .response
                                    .rect;
                                let hover_rect = if is_user {
                                    egui::Rect::from_min_max(egui::pos2(row_left, rect.top()), egui::pos2(row_left + row_width, rect.bottom()))
                                } else {
                                    rect
                                };
                                if !is_scrolling && ui.rect_contains_pointer(hover_rect) {
                                    hovered_now = Some(idx);
                                }
                                if scroll_target == Some(idx) {
                                    ui.scroll_to_rect(rect, Some(egui::Align::TOP));
                                }
                            });
                            idx += 1;
                        }
                        if self.chat.thread.interrupted && !running && editable && !undecided {
                            ui.add_space(8.0);
                            egui::Frame::new().fill(p.secondary).stroke(Stroke::new(1.0, p.border)).corner_radius(8).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    icons::show(ui, Icon::ALERT, 16.0, p.warn);
                                    ui.label(RichText::new(t.interrupted).color(p.warn));
                                    if style::pill_with(ui, Some(Icon::ROTATE), t.resume, true, false).clicked() {
                                        resume = true;
                                    }
                                });
                            });
                        }
                        if show_thinking {
                            ui.add_space(10.0);
                            style::thinking(ui, t.thinking_label, thinking_detail.as_deref());
                        }
                        ui.add_space(56.0);
                        if to_end {
                            // Also while gliding: it turns a scroll still on its
                            // way to an earlier aim toward the end.
                            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                        }
                        });
                    });
                });
            });
        for id in revealed_all {
            self.reveal.remove(&id);
        }
        if moving {
            ui.ctx().request_repaint();
        }
        self.thread_rect = out.inner_rect;
        self.thread_from_end = (out.content_size.y - out.state.clamped_offset().y - out.inner_rect.height()).max(0.0);
        self.thread_overflows = out.content_size.y > out.inner_rect.height() + 1.0;
        if let Some(d) = self.detached.as_mut() {
            if self.thread_from_end > 24.0 {
                d.left = true;
            }
        }
        let end = (out.content_size.y - out.inner_rect.height()).max(0.0);
        let offset = out.state.clamped_offset().y;
        if (glide && now >= self.aim_until && (offset - self.follow.0).abs() > 1.0 && end - offset > 24.0)
            || (following && !glide && now >= self.aim_until && (end - offset) > 24.0 && offset < prev_offset - 1.0)
        {
            // Something else moved the view (the scroll bar, a key): the user
            // took over, and the chat stops following until they are back.
            self.detached.get_or_insert(Detach { at: items_len, left: true });
        }
        if !glide {
            self.follow.0 = offset;
        }
        self.follow.1 = end;
        if scroll_target.is_some() && frames >= 1 {
            // Aimed at an item (the navigator, a search hit, a plan): read
            // there, do not glide back to the end.
            self.detached.get_or_insert(Detach { at: items_len, left: false });
        }
        // Text slides under the header and the composer instead of being cut.
        if self.prefs.background_image.is_none() {
            style::edge_fades(ui.painter(), &out, p.bg, 28.0);
        }
        if follow_paused {
            self.detached.get_or_insert(Detach { at: items_len, left: false });
        }
        if self.jump_to_latest(ui, out.inner_rect, running, items_len) {
            self.middle_scroll.cancel();
            self.scroll_to_end = true;
            self.detached = None;
        }
        if open_settings {
            self.open_settings();
        }
        if let Some(ci) = copied_idx {
            self.copied_feedback = Some((ci, std::time::Instant::now()));
        }
        if hovered_now != self.hover_item {
            self.hover_item = hovered_now;
            ui.ctx().request_repaint();
        }
        if resume {
            self.resume();
        }
        if show_older {
            self.show_older();
        }
        if let Some(a) = action {
            self.apply_item_action(a);
        }
    }

    /// A "jump to latest" button over the foot of the thread: a round arrow
    /// once the user has left the end (or is far from it), widening into a
    /// pill that says how many items arrived since. It fades and rises in,
    /// and carries an orange dot while the agent is still at work below.
    /// True when clicked.
    fn jump_to_latest(&mut self, ui: &mut egui::Ui, area: egui::Rect, running: bool, items_len: usize) -> bool {
        let far = (self.detached.is_some() && self.thread_from_end > 120.0) || self.thread_from_end > 420.0;
        let k = style::eased_bool(ui.ctx(), egui::Id::unique("jump-to-latest"), far, 0.16);
        if k <= 0.0 {
            return false;
        }
        let p = *style::palette(ui);
        let t = self.t();
        let fresh = self.detached.map(|d| items_len.saturating_sub(d.at)).unwrap_or(0);
        let label = (fresh > 0).then(|| t.jump_new.replace("{n}", &fresh.to_string()));
        let text = label.as_ref().map(|l| ui.painter().layout_no_wrap(l.clone(), egui::FontId::proportional(12.5), p.body));
        let w = text.as_ref().map(|g| g.size().x + 16.0 + 22.0 + 6.0).unwrap_or(34.0);
        let w = ui.ctx().animate_value_with_time(egui::Id::unique("jump-to-latest-w"), w, style::spatial_time(0.16));
        // It rises 6 points as it fades in.
        let rise = if style::motion() { 6.0 * (1.0 - k) } else { 0.0 };
        let c = egui::pos2(area.center().x, area.bottom() - 22.0 + rise);
        let rect = egui::Rect::from_center_size(c, egui::vec2(w, 34.0));
        let resp = ui.interact(rect, egui::Id::unique("jump-to-latest-btn"), egui::Sense::click()).on_hover_text(t.jump_latest);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, t.jump_latest));
        let ht = style::hover_t(ui, &resp);
        let mut painter = ui.painter().clone();
        painter.set_opacity(k);
        for shadow in style::float_shadows(&p) {
            painter.add(shadow.as_shape(rect, 17.0));
        }
        painter.rect(rect, 17.0, style::mix(p.card, p.sidebar_hover, ht), Stroke::new(1.0, style::mix(p.border_strong, p.accent, ht * 0.5)), egui::StrokeKind::Inside);
        let arrow_x = if text.is_some() { rect.left() + 8.0 + 11.0 } else { c.x };
        icons::paint(&painter, egui::Rect::from_center_size(egui::pos2(arrow_x, c.y), egui::vec2(16.0, 16.0)), Icon::ARROW_DOWN, style::mix(p.fg.gamma_multiply(0.82), p.fg, ht));
        if let Some(g) = text {
            if w >= g.size().x + 30.0 {
                painter.galley(egui::pos2(arrow_x + 14.0, c.y - g.size().y / 2.0), g, p.body);
            }
        }
        if running {
            painter.circle(rect.right_top() + egui::vec2(-5.0, 5.0), 3.5, p.accent, Stroke::new(1.5, p.card));
        }
        far && resp.clicked()
    }

    /// The background picture, scaled to cover the chat area, faint.
    fn paint_background(&mut self, ui: &mut egui::Ui) {
        let Some(path) = self.prefs.background_image.clone() else {
            self.background = None;
            return;
        };
        if self.background.as_ref().is_some_and(|(p, _)| *p != path) {
            self.background = None;
        }
        if self.background.is_none() || self.background_again {
            // Settings says when it could not be shown. The choice stays: it may lie
            // on a drive that is not plugged in now, so it is tried again while the
            // window shows, and when that comes to the front.
            let failed = self.prefs.background_failed.as_ref() == Some(&path);
            let to_front = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(true))));
            let limit = ui.ctx().input(|i| i.max_texture_side).min(platform::BACKGROUND_SIDE);
            if let Some(read) = self.picture.look(&path, limit as u32, !failed || to_front, ui.ctx()) {
                self.background_again = false;
                self.prefs.background_failed = read.is_none().then(|| path.clone());
                if let Some((w, h, rgba)) = read {
                    let size = [w as usize, h as usize];
                    let tex = ui.ctx().load_texture("background", egui::ColorImage::from_rgba_unmultiplied(size, &rgba), egui::TextureOptions::LINEAR);
                    self.background = Some((path, tex));
                }
            }
            if let Some(rest) = self.picture.waits_for().filter(|_| platform::window_shows(self.hwnd)) {
                ui.ctx().request_repaint_after(rest);
            }
        }
        let Some((_, tex)) = &self.background else { return };
        // The panel has a 16 px side margin; cover it too.
        let rect = ui.max_rect().expand2(egui::vec2(16.0, 0.0));
        let [w, h] = tex.resolution().map(|v| v as f32);
        // Cover: crop the picture to the area's aspect ratio.
        let (ra, ia) = (rect.width() / rect.height().max(1.0), w / h.max(1.0));
        let uv = if ia > ra {
            let k = ra / ia;
            egui::Rect::from_min_max(egui::pos2((1.0 - k) / 2.0, 0.0), egui::pos2((1.0 + k) / 2.0, 1.0))
        } else {
            let k = ia / ra;
            egui::Rect::from_min_max(egui::pos2(0.0, (1.0 - k) / 2.0), egui::pos2(1.0, (1.0 + k) / 2.0))
        };
        let tint = Color32::from_white_alpha((self.prefs.background_opacity.clamp(0.0, 1.0) * 255.0) as u8);
        ui.painter().image(tex.id(), rect, uv, tint);
    }

    /// "↑ ↓" buttons and a menu that jump between the user's prompts.
    fn prompt_navigator(&mut self, ui: &mut egui::Ui) {
        let prompts: Vec<(usize, String)> = self
            .chat
            .thread
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| match it {
                Item::User { text, .. } => Some((i, sessions::short_name(text.lines().next().unwrap_or(""), 60))),
                _ => None,
            })
            .collect();
        if prompts.len() < 2 {
            return;
        }
        let t = self.t();
        let cur = self.prompt_cursor.and_then(|c| prompts.iter().position(|(i, _)| *i == c));
        let mut jump: Option<usize> = None;
        if style::icon_button(ui, Icon::ARROW_DOWN, t.next_prompt).clicked() {
            jump = match cur {
                Some(c) if c + 1 < prompts.len() => Some(prompts[c + 1].0),
                _ => None,
            };
            if jump.is_none() {
                // Past the last prompt: back to the end, following again.
                self.prompt_cursor = None;
                self.scroll_to_end = true;
                self.detached = None;
            }
        }
        if style::icon_button(ui, Icon::ARROW_UP, t.prev_prompt).clicked() {
            jump = Some(match cur {
                Some(c) if c > 0 => prompts[c - 1].0,
                Some(_) => prompts[0].0,
                None => prompts[prompts.len() - 1].0,
            });
        }
        let list = style::icon_button(ui, Icon::LIST, t.prompts);
        egui::Popup::menu(&list).align(egui::RectAlign::BOTTOM_END).show(|ui| {
            ui.set_min_width(260.0);
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for (i, text) in &prompts {
                    if style::menu_item(ui, self.prompt_cursor == Some(*i), if text.is_empty() { "…" } else { text.as_str() }).clicked() {
                        jump = Some(*i);
                        ui.close();
                    }
                }
            });
        });
        if let Some(i) = jump {
            self.prompt_cursor = Some(i);
            self.scroll_to_item = Some(i);
        }
    }

    /// The plan at the end of the open chat that nobody decided on although its
    /// call is over: the app was closed, the turn was stopped, or it waited long
    /// enough. Switching plan mode off puts it aside.
    fn undecided_plan(&self) -> Option<plan_mode::Proposed> {
        if !self.chat.modes.planning || self.running.contains(&self.chat.chat_id) {
            return None;
        }
        self.chat.thread.open_plan().cloned()
    }

    /// The card for what waits for the user in the open chat.
    fn needs_dock(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let later = self.undecided_plan();
        let decided = self.docks.show(ui, t, &self.chat.chat_id, later.as_ref());
        if std::mem::take(&mut self.docks.guide) {
            self.focus_composer = true;
            self.guiding = Some(self.chat.chat_id.clone());
        }
        if let (Some((decision, remarks)), Some(plan)) = (decided, later) {
            self.decide_later(&plan, decision, &remarks, false);
        }
    }

    /// The decision on an [`Self::undecided_plan`]: a message starts a new turn
    /// with it. `voice`: it was said, and is answered like whatever was said.
    fn decide_later(&mut self, plan: &plan_mode::Proposed, decision: plan_mode::Decision, remarks: &str, voice: bool) {
        self.talk.await_answer(&self.chat.chat_id, voice, self.chat.external);
        let text = self.rt.block_on(plan_mode::decide_later(&self.state, &self.chat.chat_id, &plan.id, &plan.title, decision, remarks));
        let input = UserInput { chat_id: self.chat.chat_id.clone(), text, attachments: vec![], model_preset: self.chat.preset.clone(), voice };
        let state = self.state.clone();
        self.rt.spawn(async move {
            commands::submit(&state, input).await;
        });
    }

    /// The agent's task list (`todo_write`) above the composer: a header with
    /// progress and the item in progress, unfolding into the whole list.
    fn todo_dock(&mut self, ui: &mut egui::Ui) {
        let todos = self.chat.thread.todos.clone();
        if todos.is_empty() {
            return;
        }
        let running = self.running.contains(&self.chat.chat_id);
        let done = todos.iter().filter(|t| t.status == "completed").count();
        // A finished list stays only while its turn runs.
        if done == todos.len() && !running {
            return;
        }
        // While something waits for the user that comes first: the list shrinks
        // to its header, and goes when the window is low.
        let waits = docks::need(&self.chat.chat_id).is_some() || self.undecided_plan().is_some();
        if waits && ui.ctx().content_rect().height() < 640.0 {
            return;
        }
        let open = self.todos_open && !waits;
        let t = self.t();
        let p = style::palette(ui);
        let current = todos.iter().find(|t| t.status == "in_progress");
        let frame = egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(12).inner_margin(egui::Margin::symmetric(10, 6));
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            let header = ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                crate::icons::paint(ui.painter(), r, Icon::LIST_CHECKS, p.muted_fg);
                ui.label(RichText::new(format!("{} {done}/{}", t.tasks, todos.len())).size(12.5).color(p.fg));
                if let Some(c) = current {
                    let label = if c.active_form.is_empty() { &c.content } else { &c.active_form };
                    ui.add(egui::Label::new(RichText::new(label).size(12.5).color(p.muted_fg)).truncate());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let icon = if open { Icon::CHEVRON_DOWN } else { Icon::CHEVRON_RIGHT };
                    let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                    crate::icons::paint(ui.painter(), r, icon, p.muted_fg);
                });
            });
            if header.response.interact(egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.todos_open = !self.todos_open;
            }
            if open {
                // Compact rows (24 px) so a long list does not push the thread up;
                // past seven it scrolls, starting at the item in progress.
                ui.add_space(2.0);
                let row_h = 24.0;
                let current_at = todos.iter().position(|t| t.status == "in_progress");
                let scroll = egui::ScrollArea::vertical().id_salt(("todo-list", self.chat.chat_id.as_str())).max_height(row_h * 7.0).auto_shrink([false, true]);
                let scroll = match current_at {
                    Some(i) if todos.len() > 7 && !self.todos_scrolled => {
                        self.todos_scrolled = true;
                        scroll.vertical_scroll_offset((i as f32 - 2.0).max(0.0) * row_h)
                    }
                    _ => scroll,
                };
                scroll.show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for item in &todos {
                        let (row, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), egui::Sense::hover());
                        let (icon, color) = match item.status.as_str() {
                            "completed" => (Icon::CHECK_CIRCLE, p.ok),
                            "in_progress" => (Icon::CIRCLE_NOTCH, p.accent),
                            _ => (Icon::CIRCLE, p.muted_fg),
                        };
                        crate::icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(row.left() + 9.0, row.center().y), egui::vec2(14.0, 14.0)), icon, color);
                        let (fg, strike) = match item.status.as_str() {
                            "completed" => (p.muted_fg, true),
                            "in_progress" => (p.fg, false),
                            _ => (p.body, false),
                        };
                        let mut job = egui::text::LayoutJob::single_section(
                            item.content.clone(),
                            egui::TextFormat { font_id: egui::FontId::proportional(12.5), color: fg, strikethrough: if strike { Stroke::new(1.0, p.muted_fg) } else { Stroke::NONE }, ..Default::default() },
                        );
                        job.wrap = egui::text::TextWrapping { max_width: row.width() - 30.0, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                        let g = ui.painter().layout_job(job);
                        let tip = g.elided;
                        ui.painter().galley(egui::pos2(row.left() + 24.0, row.center().y - g.size().y / 2.0), g, fg);
                        if tip {
                            ui.interact(row, ui.scope_id().with(("todo-row", &item.content)), egui::Sense::hover()).on_hover_text(&item.content);
                        }
                    }
                });
            } else {
                self.todos_scrolled = false;
            }
        });
        ui.add_space(4.0);
    }

    /// Messages typed while the agent works, above the composer: they reach
    /// it before its next step. Each can be taken back to change it (into the
    /// composer) or not to send it at all, as long as the turn has not read it.
    fn queued_dock(&mut self, ui: &mut egui::Ui) {
        if self.chat.thread.queued.is_empty() {
            return;
        }
        let t = self.t();
        let p = *style::palette(ui);
        let mut take: Option<(String, bool)> = None;
        egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(12).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                icons::show(ui, Icon::CLOCK, 14.0, p.muted_fg);
                ui.label(RichText::new(t.queued).size(12.5).color(p.muted_fg));
            });
            ui.spacing_mut().item_spacing.y = 0.0;
            for (id, text) in &self.chat.thread.queued {
                let (row, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), egui::Sense::hover());
                let hovered = resp.hovered() || ui.rect_contains_pointer(row);
                let mut job = egui::text::LayoutJob::simple_singleline(text.replace('\n', " "), egui::FontId::proportional(13.0), p.body);
                job.wrap = egui::text::TextWrapping { max_width: row.width() - 90.0, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let g = ui.painter().layout_job(job);
                ui.painter().text(egui::pos2(row.left() + 4.0, row.center().y), egui::Align2::LEFT_CENTER, "\u{21B3}", egui::FontId::proportional(13.0), p.muted_fg);
                ui.painter().galley(egui::pos2(row.left() + 22.0, row.center().y - g.size().y / 2.0), g, p.body);
                if hovered {
                    let mut x = row.right() - 14.0;
                    for (icon, tip, edit) in [(Icon::X, t.queued_remove, false), (Icon::PENCIL, t.queued_edit, true)] {
                        let r = egui::Rect::from_center_size(egui::pos2(x, row.center().y), egui::vec2(24.0, 24.0));
                        let b = ui.interact(r, ui.scope_id().with((id.as_str(), edit)), egui::Sense::click()).on_hover_text(tip);
                        let ht = style::hover_t(ui, &b);
                        if ht > 0.0 {
                            ui.painter().rect_filled(r, 6.0, style::mix(Color32::TRANSPARENT, p.sidebar_hover, ht));
                        }
                        icons::paint(ui.painter(), egui::Rect::from_center_size(r.center(), egui::vec2(14.0, 14.0)), icon, style::mix(p.muted_fg, p.fg, ht));
                        if b.clicked() {
                            take = Some((id.clone(), edit));
                        }
                        x -= 28.0;
                    }
                }
            }
        });
        ui.add_space(4.0);
        if let Some((id, edit)) = take {
            // It comes back only if the turn had not read it yet. Its card goes in any
            // case: the message is in the chat by then, or was taken back on the phone.
            let input = punibot_core::agent::unqueue(&self.state, &self.chat.chat_id, &id);
            self.chat.thread.queued.retain(|(q, _)| *q != id);
            self.chat.thread.revision = self.chat.thread.revision.wrapping_add(1);
            if let Some(input) = input.filter(|_| edit) {
                self.leave_edit();
                let text = input.as_typed();
                let files = self.files_again(input.attachments);
                let now = self.take_composed();
                self.put_composed(Composed { text, files }.and(now));
                self.focus_composer = true;
            }
        }
    }

    /// The rules of the app's chats, for what the helper dock may show.
    fn chat_guard(&mut self) -> Option<punibot_core::rules::Guard> {
        if !self.dock_guard.as_ref().is_some_and(|(at, _)| at.elapsed() < std::time::Duration::from_secs(3)) {
            let cfg = self.rt.block_on(async { self.state.config.read().await.clone() });
            self.dock_guard = Some((std::time::Instant::now(), punibot_core::rules::Settings::load(&cfg).guard(true)));
            self.dock_fits.clear();
        }
        self.dock_guard.as_ref().and_then(|(_, g)| g.clone())
    }

    /// Running and recent subagents of the open chat, above the composer.
    fn subagent_dock(&mut self, ui: &mut egui::Ui) {
        if self.chat.external || self.chat.key.is_empty() {
            return;
        }
        let chat_running = self.running.contains(&self.chat.chat_id);
        let has_live_cached = self
            .subagents
            .iter()
            .any(|s| matches!(s["state"].as_str(), Some("queued" | "running" | "stopping")));
        let should_poll = self.subagents_at.is_none()
            || ((chat_running || has_live_cached)
                && self.subagents_at.is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(1000)));
        if should_poll {
            let key = self.chat.key.clone();
            self.subagents = self.rt.block_on(self.state.subagents.list_for_session(&key));
            self.subagents_at = Some(std::time::Instant::now());
        }
        let active: Vec<serde_json::Value> = self
            .subagents
            .iter()
            .filter(|s| {
                let state = s["state"].as_str().unwrap_or("");
                matches!(state, "queued" | "running" | "stopping") || s["completed_at"].as_f64().is_some_and(|c| chrono::Utc::now().timestamp() as f64 - c < 120.0)
            })
            .cloned()
            .collect();
        if active.is_empty() {
            return;
        }
        if active.iter().any(|s| matches!(s["state"].as_str(), Some("queued" | "running" | "stopping"))) {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(1000));
        }
        let t = self.t();
        let p = style::palette(ui);
        let mut cancel: Option<String> = None;
        let guard = self.chat_guard();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(t.subagents).size(12.5).color(p.muted_fg));
            for s in &active {
                let id = s["task_id"].as_str().unwrap_or("").to_string();
                let state = s["state"].as_str().unwrap_or("");
                let icon = match state {
                    "queued" | "running" | "stopping" => Icon::BOT,
                    "completed" | "done" => Icon::CHECK,
                    _ => Icon::X,
                };
                // The model chose the name: not shown when it holds a forbidden phrase.
                let label = s["label"].as_str().filter(|l| !l.is_empty() && !guard.as_ref().is_some_and(|g| !punibot_core::rules::forbidden_in(l, &g.rules).is_empty())).unwrap_or("subagent");
                let secs = s["elapsed_seconds"].as_f64().unwrap_or(0.0) as u64;
                let open = self.subagent_open.as_deref() == Some(id.as_str());
                if style::pill_with(ui, Some(icon), &format!("{label}  {}:{:02}", secs / 60, secs % 60), open, false).clicked() {
                    self.subagent_open = if open { None } else { Some(id.clone()) };
                }
            }
        });
        if let Some(open) = self.subagent_open.clone() {
            if let Some(s) = active.iter().find(|s| s["task_id"].as_str() == Some(open.as_str())) {
                // A helper's words are not held to the owner's rules (the
                // answer made of them is): here they are put right the same
                // way, and what still breaks one is not shown.
                let hidden = if punibot_core::island::ui_vi() { "(không hiện: trái quy tắc của chủ máy)" } else { "(not shown: it breaks the owner's rules)" };
                let mut fits = std::mem::take(&mut self.dock_fits);
                let mut fit = |text: &str| {
                    use punibot_core::rules::{broken, mend, Spot};
                    let Some(g) = guard.as_ref() else { return text.to_string() };
                    let shown = || {
                        let mended = mend(text, &g.rules, "", Spot::Aside);
                        if g.broken.is_some() || !broken(&mended, &g.rules, "", Spot::Aside).is_empty() { hidden.to_string() } else { mended }
                    };
                    fits.entry(text.to_string()).or_insert_with(shown).clone()
                };
                egui::Frame::new().stroke(Stroke::new(1.0, p.border)).corner_radius(10).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                    let task = s["task_description"].as_str().unwrap_or("");
                    ui.label(RichText::new(fit(task)).size(12.5));
                    for key in ["result", "error"] {
                        if let Some(v) = s[key].as_str().filter(|v| !v.is_empty()) {
                            ui.add(egui::Label::new(RichText::new(fit(v).chars().take(600).collect::<String>()).size(12.0).color(if key == "error" { p.danger } else { p.muted_fg })).wrap());
                        }
                    }
                    if matches!(s["state"].as_str(), Some("queued" | "running")) && ui.button(t.stop).clicked() {
                        cancel = Some(open.clone());
                    }
                });
                self.dock_fits = fits;
            }
        }
        if let Some(id) = cancel {
            let _ = self.rt.block_on(self.state.subagents.cancel_task(&self.state, &id));
            self.subagents_at = None;
        }
        ui.add_space(4.0);
    }

    /// Compact clickable pills for locally running PUNI Crew members, above
    /// the composer. Never blocks the UI thread and always queries with
    /// `local_only = true` so offline SSH nodes never stall polling.
    fn crew_dock(&mut self, ui: &mut egui::Ui) {
        let enabled = match self.state.config.try_read() {
            Ok(cfg) => punibot_core::crew::Settings::from_config(&cfg).enabled,
            Err(_) => {
                // Keep cached chips visible if the config lock is briefly held.
                true
            }
        };
        if !enabled {
            if let Ok(mut slot) = self.crew_dock_members.try_lock() {
                if slot.as_ref().is_some_and(|v| !v.is_empty()) {
                    *slot = Some(Vec::new());
                }
            }
            return;
        }

        // (Asking starts a program: only while Crew is in use.)
        let last = self.crew_dock_members.lock().unwrap().as_ref().map(|m| !m.is_empty());
        let should_poll = self
            .crew_dock_last
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(4))
            && punibot_core::crew::worth_asking(last);
        let busy = *self.crew_dock_busy.lock().unwrap();
        if should_poll && !busy {
            if let Ok(cfg) = self.state.config.try_read().map(|c| c.clone()) {
                self.crew_dock_last = Some(std::time::Instant::now());
                *self.crew_dock_busy.lock().unwrap() = true;
                let out = self.crew_dock_members.clone();
                let busy_flag = self.crew_dock_busy.clone();
                let ctx = ui.ctx().clone();
                self.rt.spawn(async move {
                    let mut members = punibot_core::crew::list_members(&cfg, true).await;
                    // One failure says nothing about who is running.
                    if members.is_err() {
                        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                        members = punibot_core::crew::list_members(&cfg, true).await;
                    }
                    let running = members.unwrap_or_default().into_iter().filter(|m| m.running).collect();
                    *out.lock().unwrap() = Some(running);
                    *busy_flag.lock().unwrap() = false;
                    ctx.request_repaint();
                });
            }
        }

        let members = self
            .crew_dock_members
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default();
        if members.is_empty() {
            return;
        }
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(4));

        let t = self.t();
        let p = *style::palette(ui);
        let mut open_ref: Option<String> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("{}:", t.crew_dock)).size(12.5).color(p.muted_fg));
            for m in &members {
                let display = if !m.name.is_empty() {
                    m.name.as_str()
                } else if !m.reference.is_empty() {
                    m.reference.as_str()
                } else {
                    m.id.as_str()
                };
                let label = if m.cli.is_empty() {
                    display.to_string()
                } else {
                    format!("{display} · {}", m.cli)
                };
                let target = if !m.reference.is_empty() {
                    m.reference.clone()
                } else if !m.id.is_empty() {
                    m.id.clone()
                } else {
                    m.name.clone()
                };
                if crew_dock_pill(ui, &label, &p).clicked() {
                    open_ref = Some(target);
                }
            }
        });
        ui.add_space(4.0);
        if let Some(target) = open_ref {
            self.crew_page.select_member(target);
            self.settings = None;
            self.page = Some(Page::Crew);
            self.middle_scroll.cancel();
        }
    }

    /// New pairing requests pop up so they can be approved at once.
    fn pairing_popup(&mut self, ctx: &egui::Context) {
        if self.pairing_dirty {
            self.pairing_dirty = false;
            let payload = punibot_core::pairing::list_payload();
            let requests = payload["requests"].as_array().cloned().unwrap_or_default();
            let live: HashSet<String> = requests.iter().filter_map(|r| r["code"].as_str().map(str::to_string)).collect();
            self.pairing_popups.retain(|r| r["code"].as_str().is_some_and(|c| live.contains(c)));
            let now = chrono::Utc::now().timestamp() as f64;
            for r in requests.into_iter().filter(|r| pops_up(r, now)) {
                let code = r["code"].as_str().unwrap_or("").to_string();
                if !code.is_empty() && self.pairing_seen.insert(code) {
                    self.pairing_popups.push(r);
                }
            }
        }
        let Some(r) = self.pairing_popups.first().cloned() else { return };
        let t = self.t();
        let code = r["code"].as_str().unwrap_or("").to_string();
        let (mut done, mut expired) = (false, false);
        egui::Window::new(t.pairing)
            .id(egui::Id::unique(("pairing-popup", code.clone())))
            .frame(style::dialog_frame(&ctx.global_style()))
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -16.0])
            .show(ctx, |ui| {
                style::dialog_title(ui, t.pairing, None);
                // Approved too late: the card says so before it goes.
                if r["expired"] == true {
                    ui.label(crate::channels_page::expired_text(t, &r));
                    ui.add_space(4.0);
                    done = style::secondary_button(ui, None, t.close).clicked();
                    return;
                }
                ui.label(t.pairing_request.replace("{channel}", r["channel"].as_str().unwrap_or("")).replace("{sender}", r["sender_id"].as_str().unwrap_or("")));
                ui.label(RichText::new(&code).monospace().size(18.0).strong());
                ui.horizontal(|ui| {
                    if style::primary_button(ui, Some(Icon::CHECK), t.approve).clicked() {
                        expired = punibot_core::pairing::approve_code(&code).is_err();
                        done = !expired;
                    }
                    if style::secondary_button(ui, None, t.deny).clicked() {
                        let _ = punibot_core::pairing::deny_code(&code);
                        done = true;
                    }
                    if style::secondary_button(ui, None, t.later).clicked() {
                        done = true;
                    }
                });
            });
        if expired {
            self.pairing_popups[0]["expired"] = true.into();
        } else if done {
            self.pairing_popups.remove(0);
        }
    }

    /// The microphone: talk to PUNI (with spoken replies on, the transcript is
    /// sent at once and the answer read aloud), or dictate into the composer.
    #[cfg(feature = "voice")]
    fn mic_button(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = style::palette(ui);
        if self.talk.transcribing() {
            ui.add(egui::Spinner::new().size(14.0).color(p.muted_fg)).on_hover_text(t.transcribing);
            // Nothing is sent yet: it can still be taken back.
            if style::icon_button(ui, Icon::X, t.cancel).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                self.talk.cancel();
            }
            return;
        }
        if self.talk.recording() {
            let secs = self.talk.elapsed().as_secs();
            // A level meter that grows with the input.
            let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 8.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 4.0, p.secondary);
            let mut fill = rect;
            fill.set_width(rect.width() * self.talk.mic_level().clamp(0.05, 1.0));
            ui.painter().rect_filled(fill, 4.0, p.danger);
            ui.label(RichText::new(format!("{}:{:02}", secs / 60, secs % 60)).size(12.5).color(p.danger));
            let stop_tip = if self.talk.config().auto_send { t.voice_send_now } else { t.voice_stop };
            if style::icon_button(ui, Icon::CHECK, stop_tip).clicked() {
                self.talk.finish();
            }
            if style::icon_button(ui, Icon::X, t.cancel).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                self.talk.cancel();
            }
        } else if self.talk.in_conversation() {
            // Talking hands-free: PUNI is thinking or answering, then listens again.
            if style::icon_button_sized(ui, Icon::WAVEFORM, t.voice_in_conversation, 28.0, true).clicked() {
                self.talk.end_conversation();
            }
        } else {
            let cfg = self.talk.config();
            let talk = cfg.auto_send;
            let tip = if talk { t.voice_talk } else { t.voice_input };
            if style::icon_button(ui, Icon::MIC, tip).clicked() {
                if talk && cfg.conversation {
                    self.talk.start_conversation();
                } else {
                    self.talk.start();
                }
            }
        }
        if let Some(e) = self.talk.error.clone() {
            if ui.add(egui::Label::new(RichText::new(e.as_str()).size(12.0).color(p.danger)).truncate().sense(egui::Sense::click())).on_hover_text(e.as_str()).clicked() {
                self.talk.error = None;
            }
        }
    }

    /// Spoken words go into the composer, behind what stands there.
    fn write_down(&mut self, words: &str) {
        if !self.composer.trim().is_empty() {
            self.composer.push(' ');
        }
        self.composer.push_str(words);
        self.focus_composer = true;
    }

    /// Every frame, even with the window hidden: the microphone's pause
    /// detection and transcript, "Hey PUNI", the mascot's lines and feelings,
    /// and the loudness of a spoken reply for her mouth.
    fn voice_tick(&mut self, ctx: &egui::Context) {
        let t = tr(&self.prefs.language);
        // A lesson for "Hey PUNI" ends with its page, however that was left.
        if !self.settings.as_ref().is_some_and(|s| s.on_voice()) || ctx.input(|i| i.viewport().minimized == Some(true)) {
            self.talk.end_lesson();
        }
        // A click on the mascot while she listens: that was all. While she speaks: be quiet.
        if self.mascot.take_hushed() {
            if self.talk.recording() {
                self.talk.finish();
            } else {
                self.talk.stop_speaking();
            }
        }
        if let Some(text) = self.talk.poll(&self.rt, &self.state, ctx) {
            if text.trim().is_empty() {
                self.talk.error = Some(t.voice_nothing_heard.to_string());
            } else if self.talk.config().auto_send || self.talk.in_conversation() {
                self.send_spoken(&text);
            } else {
                self.write_down(&text);
            }
        }
        // Not sent by itself: its end is missing. (It is a message of its own,
        // no part of an older one that is being changed.)
        let unsent = self.talk.take_unsent();
        if let Some(words) = &unsent {
            self.leave_edit();
            self.write_down(words);
        }
        if self.talk.take_called() {
            let draft = self.editing.iter().flat_map(|e| &e.before.files);
            self.before_call = self.attachments.iter().chain(draft).cloned().collect();
            self.mascot.called();
        }
        self.talk.collect_errors();
        if self.talk.take_goodbye() {
            self.mascot.caption(t.voice_goodbye);
            self.mascot.feel("happy", Some("wave"));
        }
        // She said goodbye herself: a wave, no more words.
        if self.talk.take_said_goodbye() {
            self.mascot.feel("happy", Some("wave"));
        }
        if self.talk.take_ended_quietly() {
            self.mascot.caption(t.voice_conv_end);
        }
        // A problem also shows in the mascot's bubble (the window may be hidden).
        if let Some(e) = self.talk.error.as_deref() {
            // The two that happen for real, in the user's language.
            let plain = if e == crate::talk::MIC_WAITS {
                Some(t.voice_mic_waits)
            } else if crate::talk::mic_refused(e) {
                Some(t.voice_no_mic)
            } else if e.contains("quota is used up") {
                Some(t.voice_quota)
            } else if e.contains("puts its own certificate") {
                Some(t.voice_intercepted)
            } else {
                None
            };
            if let Some(p) = plain {
                self.talk.error = Some(p.to_string());
            }
        }
        if let (Some(_), Some(e)) = (&unsent, self.talk.error.as_mut()) {
            e.push(' ');
            e.push_str(t.voice_unsent);
        }
        if let Some(e) = self.talk.take_new_error() {
            self.mascot.caption(&e);
        }
        for line in self.mascot.take_said() {
            self.talk.mascot_line(&line);
        }
        // What was understood while you think: the mascot waits for the rest.
        let heard = self.talk.heard_so_far();
        if heard != self.heard_shown {
            if let Some(h) = &heard {
                self.mascot.caption(&format!("{}\u{2026}", h.trim_end_matches(['.', '\u{2026}', ' '])));
            }
            self.heard_shown = heard;
        }
        if let Some(c) = self.talk.take_caption() {
            // The bubble shows what is said, without audio tags such as [laughs].
            self.mascot.caption(&punibot_core::tts::speakable(&c, false));
        }
        for (mood, gesture) in self.talk.take_moods() {
            self.mascot.feel(&mood, gesture.as_deref());
        }
        let playing = self.talk.speaker.is_playing();
        self.mascot.set_voice(playing, self.talk.speaker.level(), self.talk.recording(), t);
        if playing || self.talk.speaking() || self.talk.recording() || self.talk.in_conversation() {
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
        }
    }

    fn composer(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = style::palette(ui);
        let running = self.running.contains(&self.chat.chat_id);

        // Command suggestions while typing "/…" (closed with Esc until the text changes).
        let typed = self.composer.trim_start().to_string();
        self.palette_shown = false;
        if self.palette_dismissed.as_deref().is_some_and(|d| d != self.composer) {
            self.palette_dismissed = None;
        }
        let dismissed = self.palette_dismissed.is_some();
        if !dismissed && typed.starts_with('/') && !typed.contains(' ') && !typed.contains('\n') {
            // Custom commands of this folder, read again every few seconds.
            let folder = self.chat.scope.project_path.clone();
            let stale = self.custom_commands.0 != folder || self.custom_commands.1.is_none_or(|at| at.elapsed() > std::time::Duration::from_secs(5));
            if stale {
                let list = punibot_core::coding::commands::list(std::path::Path::new(&folder))
                    .into_iter()
                    .map(|c| (format!("/{}", c.name), if c.argument_hint.is_empty() { c.description } else { format!("{} {}", c.argument_hint, c.description) }))
                    .collect();
                self.custom_commands = (folder, Some(std::time::Instant::now()), list);
            }
            let mut pick: Option<String> = None;
            let hits: Vec<(String, String)> = commands::command_list()
                .iter()
                .map(|(c, d)| (c.to_string(), d.to_string()))
                .chain(self.custom_commands.2.iter().cloned())
                .filter(|(c, _)| c.starts_with(typed.as_str()))
                .collect();
            if !hits.is_empty() {
                self.palette_shown = true;
                if ui.input(|i| i.key_pressed(Key::Tab)) {
                    pick = Some(hits[0].0.clone());
                }
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(Stroke::new(1.0, p.border_strong))
                    .corner_radius(8)
                    .shadow(egui::Shadow { offset: [0, 6], blur: 20, spread: 0, color: p.shadow })
                    .inner_margin(6)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical().id_salt("cmd-palette").max_height(220.0).show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (cmd, desc) in &hits {
                                let (row_rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), egui::Sense::click());
                                if r.hovered() {
                                    ui.painter().rect_filled(row_rect, 8.0, p.sidebar_hover);
                                }
                                let cg = ui.painter().layout_no_wrap(cmd.clone(), egui::FontId::new(12.5, egui::FontFamily::Monospace), p.accent);
                                let cw = cg.size().x + 12.0;
                                let chip_rect = egui::Rect::from_min_size(egui::pos2(row_rect.left() + 8.0, row_rect.center().y - 10.0), egui::vec2(cw, 20.0));
                                ui.painter().rect_filled(chip_rect, 6.0, p.accent_soft);
                                ui.painter().galley(egui::pos2(chip_rect.center().x - cg.size().x / 2.0, chip_rect.center().y - cg.size().y / 2.0), cg, p.accent);
                                let dg = ui.painter().layout_no_wrap(desc.clone(), egui::FontId::proportional(12.5), if r.hovered() { p.fg } else { p.muted_fg });
                                ui.painter().galley(egui::pos2(chip_rect.right() + 10.0, row_rect.center().y - dg.size().y / 2.0), dg, if r.hovered() { p.fg } else { p.muted_fg });
                                if r.clicked() {
                                    pick = Some(cmd.clone());
                                }
                            }
                        });
                    });
                ui.add_space(6.0);
            }
            if let Some(cmd) = pick {
                self.composer = format!("{cmd} ");
                self.focus_composer = true;
            }
        }
        self.edit_bar(ui);

        let focus_t = ui.ctx().animate_bool_responsive(egui::Id::unique("composer-ring"), self.composer_focused);
        // The focused input: the hairline darkens a step and the card lifts
        // a little (no coloured ring: the caret already says where typing goes).
        let ring = Stroke::new(1.0, style::mix(p.border, p.border_strong, focus_t));
        let lift = (4.0 + 4.0 * focus_t) as i8;
        // Two shadows: a tight one for the edge (painted under the card once its
        // size is known) and a soft one that grows as the card lifts on focus.
        let [contact, ambient] = style::float_shadows(p);
        let ambient = egui::Shadow { offset: [0, lift], blur: (14.0 + 10.0 * focus_t) as u8, ..ambient };
        let contact_at = ui.painter().add(egui::Shape::Noop);
        let card = egui::Frame::new()
            .fill(p.card)
            .stroke(ring)
            .corner_radius(18)
            .shadow(ambient)
            .inner_margin(egui::Margin { left: 10, right: 10, top: 9, bottom: 9 });
        let card_rect = card.show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Attachments as chips.
            if !self.attachments.is_empty() {
                let mut remove = None;
                ui.horizontal_wrapped(|ui| {
                    for (i, path) in self.attachments.iter().enumerate() {
                        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        if style::pill_with(ui, Some(Icon::PAPERCLIP), &name, true, false).on_hover_text(format!("{path}\n{}", t.delete)).clicked() {
                            remove = Some(i);
                        }
                    }
                });
                if let Some(i) = remove {
                    self.attachments.remove(i);
                }
                ui.add_space(4.0);
            }
            // One row: attach on the left, the text, then mic and send.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if style::icon_button_sized(ui, Icon::PLUS, t.attach, 32.0, false).clicked() {
                    if let Some(files) = rfd::FileDialog::new().set_directory(&self.chat.scope.project_path).pick_files() {
                        self.attachments.extend(files.iter().map(|f| punibot_core::workspaces::clean_win_path(f)));
                    }
                }
                let right_w = 36.0 + 6.0 + if cfg!(feature = "voice") { 28.0 + 6.0 } else { 0.0 } + if self.talk.speaking() { 34.0 } else { 0.0 } + if self.talk.transcribing() { 20.0 } else { 0.0 };
                let edit_w = (ui.available_width() - right_w).max(80.0);
                let resp = ui
                    .allocate_ui_with_layout(egui::vec2(edit_w, 24.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                        let guiding = running && self.guiding.as_deref() == Some(self.chat.chat_id.as_str());
                        let hint = match docks::need(&self.chat.chat_id) {
                            None if guiding => t.compose_hint_guide,
                            Some(Need::Answer) => t.compose_hint_answer,
                            Some(Need::PlanDecision) => t.compose_hint_decide,
                            None if self.undecided_plan().is_some() => t.compose_hint_decide,
                            _ if self.chat.modes.planning => t.compose_hint_plan,
                            _ => t.compose_hint,
                        };
                        let edit = egui::TextEdit::multiline(&mut self.composer)
                            // The top margin puts one row of text on the centre line of the
                            // "+", mic and send buttons.
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin { left: 0, right: 0, top: 5, bottom: 0 }))
                            .hint_text(RichText::new(hint).color(p.muted_fg))
                            .desired_rows(1)
                            .desired_width(edit_w)
                            .font(egui::FontId::proportional(15.5))
                            .return_key(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, Key::Enter))
                            .id_salt("composer");
                        egui::ScrollArea::vertical().id_salt("composer-scroll").max_height(220.0).show(ui, |ui| ui.add(edit)).inner
                    })
                    .inner;
                if std::mem::take(&mut self.focus_composer) {
                    resp.request_focus();
                }
                // Up in an empty composer: the last message, to send again or fix.
                if resp.has_focus() && self.composer.is_empty() && ui.input(|i| i.key_pressed(Key::ArrowUp) && i.modifiers.is_none()) {
                    if let Some(last) = Composed::last_sent(&self.chat.thread.items) {
                        let files = self.files_again(last.files);
                        let now = self.take_composed();
                        self.put_composed(now.and(Composed { text: last.text, files }));
                        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), resp.id) {
                            let end = egui::text::CCursor::new(self.composer.chars().count());
                            state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
                            state.store(ui.ctx(), resp.id);
                        }
                    }
                }
                self.composer_focused = resp.has_focus();
                // Not while the key is held down: what comes back into the composer
                // behind an edited message would go out as well.
                let enter = (resp.has_focus() || resp.lost_focus())
                    && ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, repeat: false, .. })) && !i.modifiers.shift && !i.modifiers.ctrl && !i.modifiers.alt);
                if self.talk.speaking() && style::icon_button(ui, Icon::SPEAKER_SLASH, t.stop_speaking).clicked() {
                    self.talk.stop_speaking();
                }
                #[cfg(feature = "voice")]
                self.mic_button(ui);
                let can_send = !self.composer.trim().is_empty() || !self.attachments.is_empty();
                if (running || commands::own_runs(&self.chat.chat_id)) && !can_send {
                    if style::send_button(ui, true, true).on_hover_text(t.stop).clicked() {
                        self.stop();
                    }
                } else if style::send_button(ui, false, can_send).on_hover_text(t.send).clicked() || (enter && can_send) {
                    self.composer = self.composer.trim_end_matches('\n').to_string();
                    self.send();
                    self.focus_composer = true;
                }
            });
        })
        .response
        .rect;
        ui.painter().set(contact_at, contact.as_shape(card_rect, 18.0));
        // Under the card, as quiet text buttons: model, permission, folder.
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.add_space(6.0);
            self.model_picker(ui);
            self.effort_picker(ui);
                // Permission (workspace boundary).
                let restricted = self.chat.scope.restrict_to_workspace;
                let presp = style::pill_with(ui, Some(if restricted { Icon::LOCK } else { Icon::LOCK_OPEN }), if restricted { t.restricted } else { t.full_access }, false, !self.chat.temporary)
                    .on_hover_text(t.restricted_help);
                let mut new_restrict = None;
                if !self.chat.temporary {
                    egui::Popup::menu(&presp).align(self.composer_menu_align()).gap(6.0).show(|ui| {
                        ui.set_min_width(200.0);
                        ui.set_max_width(200.0);
                        if crate::style::menu_item(ui, restricted, t.restricted).clicked() {
                            new_restrict = Some(true);
                            ui.close();
                        }
                        if crate::style::menu_item(ui, !restricted, t.full_access).clicked() {
                            new_restrict = Some(false);
                            ui.close();
                        }
                    });
                }
                if let Some(r) = new_restrict.filter(|r| *r != restricted) {
                    self.chat.scope = self.rt.block_on(sessions::change_scope(&self.state, &self.chat.key, None, Some(r)));
                }
                // The working folder sits in the same toolbar.
                let folder = self.chat.scope.project_name.clone().unwrap_or_else(|| self.chat.scope.project_path.clone());
                let short: String = if folder.chars().count() > 20 { format!("{}…", folder.chars().take(19).collect::<String>()) } else { folder.clone() };
                if style::pill_with(ui, Some(Icon::FOLDER), &short, false, true).on_hover_text(format!("{}: {}\n{}", t.workspace, self.chat.scope.project_path, t.choose_folder)).clicked() {
                    if let Some(dir) = rfd::FileDialog::new().set_directory(&self.chat.scope.project_path).pick_folder() {
                        let path = punibot_core::workspaces::clean_win_path(&dir);
                        self.given_folders.picked(&path);
                        self.chat.scope = self.rt.block_on(sessions::change_scope(&self.state, &self.chat.key, Some(path.as_str()), None));
                    }
                }
                // Plan mode, and (only while it is on) asking before each change.
                let modes = self.chat.modes;
                // A narrow window has room for the icon only.
                let text = if ui.available_width() >= 150.0 { t.plan_mode } else { "" };
                if style::mode_pill(ui, Icon::PLAN, text, modes.planning).on_hover_text(t.plan_mode_tip).clicked() {
                    plan_mode::set(&self.state, &self.chat.key, !modes.planning);
                    self.chat.modes.planning = !modes.planning;
                    self.focus_composer = true;
                }
                let text = if ui.available_width() >= 150.0 { t.asks_first } else { "" };
                if modes.asking && style::mode_pill(ui, Icon::SHIELD_CHECK, text, true).on_hover_text(t.asks_first_tip).clicked() {
                    plan_mode::set_asking(&self.state, &self.chat.key, false);
                    self.chat.modes.asking = false;
                }
        });
        ui.add_space(4.0);
    }

    /// Right above the text: that an older message is being changed and what
    /// sending it does, or why it did not go out.
    fn edit_bar(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = *style::palette(ui);
        let editing = self.editing.is_some();
        let note = self.edit_note.as_ref().map(|n| match n {
            EditNote::FilesGone(names) => t.edit_files_gone.replace("{x}", &names.join(", ")),
            EditNote::Busy => t.edit_busy.to_string(),
            EditNote::Gone => t.edit_gone.to_string(),
            EditNote::Failed => t.edit_failed.to_string(),
        });
        if !editing && note.is_none() {
            return;
        }
        let mut close = false;
        egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(12).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let font = egui::FontId::proportional(13.0);
            // The text wraps beside the button.
            let button = if editing { ui.painter().layout_no_wrap(t.cancel.to_string(), font.clone(), p.fg).size().x + 24.0 } else { 28.0 };
            let part = |color| egui::TextFormat { color, font_id: font.clone(), ..Default::default() };
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = (ui.available_width() - 22.0 - button - 10.0).max(80.0);
            if editing {
                job.append(t.edit_bar, 0.0, part(p.body));
            }
            if let Some(n) = &note {
                if editing {
                    job.append("\n", 0.0, part(p.body));
                }
                job.append(n, 0.0, part(p.warn));
            }
            let text = ui.painter().layout_job(job);
            let (row, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), text.size().y.max(28.0)), egui::Sense::hover());
            let y = row.center().y;
            icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(row.left() + 7.0, y), egui::vec2(14.0, 14.0)), if editing { Icon::PENCIL } else { Icon::INFO }, p.muted_fg);
            ui.painter().galley(egui::pos2(row.left() + 22.0, y - text.size().y / 2.0), text, p.body);
            let spot = egui::Rect::from_min_max(egui::pos2(row.right() - button, y - 14.0), egui::pos2(row.right(), y + 14.0));
            let mut right = ui.new_child(egui::UiBuilder::new().id_salt("edit-bar").max_rect(spot).layout(egui::Layout::right_to_left(egui::Align::Center)));
            close = if editing { style::pill_with(&mut right, None, t.cancel, true, false).clicked() } else { style::icon_button(&mut right, Icon::X, t.close).clicked() };
        });
        ui.add_space(6.0);
        if close {
            self.cancel_edit();
        }
    }

    fn open_settings(&mut self) {
        self.middle_scroll.cancel();
        let cfg = self.rt.block_on(async { self.state.config.read().await.clone() });
        // The open one goes first: the new one finds what was left unsaved in it.
        self.settings = None;
        self.settings = Some(SettingsWindow::new(cfg));
    }

    fn sync_tray_mascot(&self) {
        if let Some(tr) = &self.tray {
            tr.items.mascot.set_checked(self.prefs.mascot_enabled);
        }
    }

    fn mascot_context_menu(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        // The desktop pet failed: why, "Try again" and "Open log".
        if crate::mascot::pet_failure_menu(ui, t, &mut self.prefs) {
            self.prefs.save();
            self.sync_tray_mascot();
            ui.close();
        }
        let desktop_label = if self.prefs.mascot_desktop_mode { t.mascot_recall_app } else { t.mascot_pop_out };
        if style::menu_action(ui, Icon::EXTERNAL, desktop_label, false).clicked() {
            self.prefs.mascot_enabled = true;
            self.prefs.mascot_desktop_mode = !self.prefs.mascot_desktop_mode;
            self.prefs.save();
            self.sync_tray_mascot();
            ui.close();
        }
        if self.prefs.mascot_desktop_mode
            && style::menu_item(ui, self.prefs.mascot_click_through, t.mascot_click_through).clicked()
        {
            self.prefs.mascot_click_through = !self.prefs.mascot_click_through;
            self.prefs.save();
            ui.close();
        }
        style::menu_separator(ui);
        for o in punibot_mascot::Outfit::ALL {
            let worn = self.prefs.mascot_outfit == o.id();
            if style::menu_item(ui, worn, o.label(self.prefs.language.is_vi())).clicked() && !worn {
                self.prefs.mascot_outfit = o.id().into();
                self.prefs.save();
                ui.close();
            }
        }
        style::menu_separator(ui);
        if style::menu_action(ui, Icon::ROTATE, t.mascot_reset_all, false).clicked() {
            self.prefs.mascot_enabled = true;
            self.prefs.mascot_scale = 1.0;
            self.prefs.mascot_desktop_pos = None;
            self.prefs.mascot_click_through = false;
            self.prefs.save();
            self.sync_tray_mascot();
            ui.close();
        }
    }

    #[allow(dead_code)]
    fn sidebar_mascot_row(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let p = *style::palette(ui);
        let avail = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(avail, 34.0), egui::Sense::click());
        let mut on = self.prefs.mascot_enabled;
        let sw_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 24.0, rect.center().y), egui::vec2(32.0, 18.0));
        let sw_resp = ui.interact(sw_rect, ui.make_persistent_id("sidebar-mascot-sw"), egui::Sense::click());
        let hov = resp.hovered() || sw_resp.hovered();
        if hov {
            ui.painter().rect_filled(rect, 9.0, p.sidebar_hover);
        }
        let ic_color = if on { p.accent } else { p.sidebar_muted };
        let fg_color = if on || hov { p.fg } else { p.sidebar_fg };
        icons::paint(
            ui.painter(),
            egui::Rect::from_center_size(egui::pos2(rect.left() + 18.0, rect.center().y), egui::vec2(16.0, 16.0)),
            Icon::SPARKLES,
            ic_color,
        );
        ui.painter().text(
            egui::pos2(rect.left() + 36.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            t.mascot,
            egui::FontId::new(13.5, if on { style::sb() } else { egui::FontFamily::Proportional }),
            fg_color,
        );
        let toggled = resp.clicked() || sw_resp.clicked();
        if toggled {
            on = !on;
            self.prefs.mascot_enabled = on;
            self.prefs.save();
            self.sync_tray_mascot();
        }
        let how_on = ui.ctx().animate_bool_responsive(sw_resp.id, on);
        let off = if hov { p.border_strong.gamma_multiply(1.15) } else { p.border_strong };
        let sw_fill = egui::lerp(egui::Rgba::from(off)..=egui::Rgba::from(p.accent), how_on);
        ui.painter().rect_filled(sw_rect, 9.0, Color32::from(sw_fill));
        let knob_x = egui::lerp(sw_rect.left() + 9.0..=sw_rect.right() - 9.0, how_on);
        ui.painter().circle_filled(egui::pos2(knob_x, sw_rect.center().y + 0.5), 7.0, Color32::from_black_alpha(28));
        ui.painter().circle_filled(egui::pos2(knob_x, sw_rect.center().y), 7.0, Color32::WHITE);

        let combo = resp.union(sw_resp).on_hover_text(t.mascot_toggle_tip);
        combo.context_menu(|ui| self.mascot_context_menu(ui));
    }

    fn draw_mascot(&mut self, ctx: &egui::Context, dark: bool) {
        if !self.prefs.mascot_desktop_mode && self.settings.as_ref().is_some_and(|w| w.on_island()) {
            return;
        }
        let running = self.running.contains(&self.chat.chat_id);
        let streaming = self
            .chat
            .thread
            .items
            .iter()
            .rev()
            .take(4)
            .any(|i| matches!(i, Item::Assistant { streaming: true, .. }));
        let typing = self.composer_focused && !self.composer.is_empty();
        let t = tr(&self.prefs.language);
        let out = self.mascot.show(
            ctx,
            t,
            &mut self.prefs,
            crate::mascot::MascotInput { running, streaming, typing, dark, ..Default::default() },
        );
        if out.prefs_changed {
            self.prefs.save();
            self.sync_tray_mascot();
        }
    }

    /// The keys every desktop chat app has: Ctrl+Tab / Ctrl+Shift+Tab to the
    /// next or previous chat in the sidebar's order, Ctrl+B to fold the
    /// sidebar, Esc to leave the edit of an older message or to stop the
    /// answer, Up in an empty composer for the last message, Ctrl+/ for the
    /// list of them all.
    fn shortcuts(&mut self, ctx: &egui::Context) {
        let back = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Tab));
        let next = !back && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Tab));
        if back || next {
            // The order the sidebar shows now (it may be folded and not drawn).
            self.ensure_session_groups();
            let g = &self.session_groups;
            let order: Vec<usize> = g.pinned.iter().chain(&g.today).chain(&g.yesterday).chain(&g.week).chain(&g.older).copied().collect();
            if !order.is_empty() {
                let at = order.iter().position(|&i| self.sessions.get(i).is_some_and(|s| s.key == self.chat.key));
                let n = order.len();
                let to = match at {
                    Some(a) if back => (a + n - 1) % n,
                    Some(a) => (a + 1) % n,
                    None => 0,
                };
                if let Some(s) = self.sessions.get(order[to]).cloned() {
                    self.page = None;
                    self.open_session(&s);
                }
            }
        }
        // Only the chat view can fold the sidebar (pages and Settings always show it).
        if self.page.is_none() && self.settings.is_none() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::B)) {
            self.prefs.sidebar_collapsed = !self.prefs.sidebar_collapsed;
            self.prefs.save();
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Slash)) {
            self.shortcuts_open = !self.shortcuts_open;
        }
        // Esc stops the answer when nothing else takes it: the scrolling with the
        // middle button (which uses the key up), a menu, a dialog, a card that
        // waits for the user, the recorder, or a field other than the composer
        // that has the focus (the sidebar search closes on Esc).
        let running = self.running.contains(&self.chat.chat_id);
        let esc = !self.middle_scroll.take_escape(ctx) && ctx.input(|i| i.key_pressed(Key::Escape));
        let search_id = egui::Id::unique("sidebar-search");
        // The "/" list closes on Esc; the sidebar search empties and closes.
        if esc && self.palette_shown {
            self.palette_dismissed = Some(self.composer.clone());
        }
        if esc && self.focus_prev == Some(search_id) {
            self.search.clear();
            self.search_open = false;
        }
        // egui has already dropped the focus on Esc: last frame's says who had it.
        let other_field = self.focus_prev.is_some() && !self.composer_focused;
        let busy_elsewhere = egui::Popup::is_any_open(ctx)
            || other_field
            || self.palette_shown
            || self.talk.recording()
            || self.talk.transcribing()
            || self.shortcuts_open
            || self.renaming.is_some()
            || self.confirm_delete.is_some()
            || self.settings.is_some()
            || self.page.is_some()
            || docks::need(&self.chat.chat_id).is_some();
        if esc && !busy_elsewhere {
            // What is being written comes first; once more, and the answer stops.
            if self.editing.is_some() {
                self.cancel_edit();
            } else if running || commands::own_runs(&self.chat.chat_id) {
                self.stop();
            }
        }
    }

    fn shortcuts_sheet(&mut self, ctx: &egui::Context) {
        if !self.shortcuts_open {
            return;
        }
        let t = self.t();
        let rows: [(&str, &str); 10] = [
            ("Ctrl+N", t.new_chat),
            ("Ctrl+K", t.key_search),
            ("Ctrl+Tab", t.key_next_chat),
            ("Ctrl+Shift+Tab", t.key_prev_chat),
            ("Ctrl+B", t.key_sidebar),
            ("Enter", t.send),
            ("Shift+Enter", t.key_newline),
            ("Esc", t.key_stop),
            ("\u{2191}", t.key_last_message),
            ("Ctrl+/", t.shortcuts),
        ];
        let resp = style::modal(ctx, "shortcuts").show(ctx, |ui| {
            ui.set_width(420.0);
            style::dialog_title(ui, t.shortcuts, None);
            let p = *style::palette(ui);
            for (keys, what) in rows {
                let (row, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), egui::Sense::hover());
                ui.painter().text(row.left_center(), egui::Align2::LEFT_CENTER, what, egui::FontId::proportional(13.5), p.body);
                // Each key a small cap with a hairline, right-aligned.
                let mut x = row.right();
                for key in keys.rsplit('+') {
                    let g = ui.painter().layout_no_wrap(key.to_string(), egui::FontId::proportional(12.0), p.fg);
                    let w = (g.size().x + 12.0).max(22.0);
                    let cap = egui::Rect::from_min_size(egui::pos2(x - w, row.center().y - 11.0), egui::vec2(w, 22.0));
                    ui.painter().rect(cap, 6.0, p.secondary, Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
                    ui.painter().galley(cap.center() - g.size() / 2.0, g, p.fg);
                    x -= w + 4.0;
                }
            }
            style::dialog_footer(ui, |ui| {
                if style::secondary_button(ui, None, t.close).clicked() {
                    self.shortcuts_open = false;
                }
            });
        });
        if resp.should_close() {
            self.shortcuts_open = false;
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        self.pairing_popup(ctx);
        self.shortcuts_sheet(ctx);
        if self.context_open && self.page.is_none() {
            let key = self.chat.key.clone();
            let lang = self.prefs.language.clone();
            crate::context_view::show_context_window(ctx, &mut self.context_open, &lang, &self.rt, &self.state, &key);
        }
        let t = self.t();
        if let Some((key, mut text)) = self.renaming.take() {
            let mut keep = true;
            let resp = style::modal(ctx, "rename").show(ctx, |ui| {
                ui.set_width(380.0);
                style::dialog_title(ui, t.rename, None);
                let edit = ui.add(crate::style::line_edit(&mut text).desired_width(f32::INFINITY));
                edit.request_focus();
                style::dialog_footer(ui, |ui| {
                    if style::primary_button(ui, None, t.save).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                        self.failed = self.rt.block_on(sessions::rename(&self.state, &key, &text)).err();
                        keep = false;
                    }
                    if style::secondary_button(ui, None, t.cancel).clicked() {
                        keep = false;
                    }
                });
            });
            if keep && !resp.should_close() {
                self.renaming = Some((key, text));
            }
        }

        if let Some(key) = self.confirm_delete.clone() {
            let mut done = false;
            let resp = style::modal(ctx, "delete").show(ctx, |ui| {
                ui.set_width(380.0);
                style::dialog_title(ui, t.delete, Some(t.delete_confirm));
                style::dialog_footer(ui, |ui| {
                    if style::danger_button(ui, Some(Icon::TRASH), t.delete).clicked() {
                        self.failed = self.rt.block_on(sessions::delete(&self.state, &key)).err();
                        if self.chat.key == key && self.failed.is_none() {
                            self.start_new_chat(false);
                        }
                        done = true;
                    }
                    if style::secondary_button(ui, None, t.cancel).clicked() {
                        done = true;
                    }
                });
            });
            if done || resp.should_close() {
                self.confirm_delete = None;
            }
        }

        if self.tray_notice_open {
            let mut close = false;
            style::modal(ctx, "tray-notice").show(ctx, |ui| {
                ui.set_width(380.0);
                style::dialog_title(ui, "PUNI", Some(t.tray_notice));
                style::dialog_footer(ui, |ui| {
                    if style::primary_button(ui, None, "OK").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.tray_notice_open = false;
                self.prefs.tray_notice_shown = true;
                self.prefs.save();
                self.keep_place();
                self.talk.end_lesson();
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        // config.json could not be read, the settings or a change to a chat could
        // not be saved, or files were put back that a command had taken when PUNI ended.
        if let Some(text) = self.failed.clone().or_else(punibot_core::config::trouble) {
            style::modal(ctx, "config-trouble").show(ctx, |ui| {
                ui.set_width(440.0);
                style::dialog_title(ui, "PUNI", Some(&text));
                style::dialog_footer(ui, |ui| {
                    if style::primary_button(ui, None, "OK").clicked() && self.failed.take().is_none() {
                        punibot_core::config::trouble_read();
                    }
                });
            });
        }
    }
    fn sync_theme(&mut self, ctx: &egui::Context, from_event: bool) {
        let resolved = punibot_core::theme::resolved_active();
        style::apply_theme(ctx, &resolved);
        self.title_bar_dark = None;
        if from_event {
            if let Some(mode) = resolved.mode.as_deref() {
                self.prefs.theme = match mode {
                    "light" => ThemeChoice::Light,
                    "dark" => ThemeChoice::Dark,
                    "system" => ThemeChoice::System,
                    _ => self.prefs.theme,
                };
            }
            self.prefs.theme_text_size(resolved.font_scale);
            match resolved.wallpaper {
                Some(Some((path, op))) => {
                    // (Also the same one: it may have been painted anew.)
                    self.background_again = true;
                    self.prefs.background_failed = None;
                    self.prefs.background_image = Some(path);
                    self.prefs.background_opacity = op.clamp(0.0, 1.0);
                }
                Some(None) => {
                    self.background = None;
                    self.prefs.background_image = None;
                }
                None => {}
            }
            apply_look(ctx, &self.prefs);
            self.prefs.save();
            ctx.request_repaint();
        }
    }
}

/// Windows' own handle of the window (0: none).
fn hwnd_of(window: &impl raw_window_handle::HasWindowHandle) -> isize {
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(raw_window_handle::RawWindowHandle::Win32(w)) => w.hwnd.get(),
        _ => 0,
    }
}

fn apply_look(ctx: &egui::Context, prefs: &Prefs) {
    ctx.set_theme(match prefs.theme {
        ThemeChoice::System => egui::ThemePreference::System,
        ThemeChoice::Light => egui::ThemePreference::Light,
        ThemeChoice::Dark => egui::ThemePreference::Dark,
    });
    ctx.set_zoom_factor(prefs.font_scale.clamp(0.8, 1.6));
}

/// Header mascot toggle pill: Sparkles icon + label + live status dot.
/// The caption of a chat group in the sidebar: small muted text with a
/// chevron that turns as the group folds; click to fold or unfold.
fn group_caption(ui: &mut egui::Ui, text: &str, open: bool) -> egui::Response {
    let p = style::palette(ui);
    ui.add_space(8.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 26.0), egui::Sense::click());
    let ht = style::hover_t(ui, &resp);
    let turn = ui.ctx().animate_bool_with_time(resp.id.with("turn"), open, 0.14);
    let color = style::mix(p.sidebar_muted, p.fg, ht);
    let galley = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(12.0), color);
    let w = galley.size().x;
    ui.painter().galley(egui::pos2(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0), galley, color);
    style::paint_chevron(ui.painter(), egui::pos2(rect.left() + 10.0 + w + 10.0, rect.center().y), 11.0, turn, color);
    resp
}

/// One section tab of a top bar (unused by the sidebar layout).
#[allow(dead_code)]
fn nav_tab(ui: &mut egui::Ui, icon: Icon, label: &str, active: bool, compact: bool) -> egui::Response {
    let p = style::palette(ui);
    let font = egui::FontId::new(13.5, if active { style::sb() } else { egui::FontFamily::Proportional });
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, p.fg);
    let w = if compact { 40.0 } else { galley.size().x + 46.0 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 34.0), egui::Sense::click());
    let ht = style::hover_t(ui, &resp);
    let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), active, 0.16);
    let fill = style::mix(style::mix(Color32::TRANSPARENT, p.sidebar_hover, ht), p.sidebar_selected, on);
    if fill.a() > 0 {
        ui.painter().rect_filled(rect, 10.0, fill);
    }
    let ix = if compact { rect.center().x } else { rect.left() + 20.0 };
    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(ix, rect.center().y), egui::vec2(18.0, 18.0)), icon, style::mix(style::mix(p.muted_fg, p.fg, ht), p.accent, on));
    if !compact {
        let color = style::mix(p.body, p.fg, ht.max(on));
        ui.painter().galley_with_override_text_color(egui::pos2(rect.left() + 34.0, rect.center().y - galley.size().y / 2.0), galley, color);
        resp
    } else {
        resp.on_hover_text(label)
    }
}

/// One 40 px button of a vertical rail (unused by the top-bar layout).
#[allow(dead_code)]
fn rail_button(ui: &mut egui::Ui, icon: Icon, tip: &str, active: bool) -> egui::Response {
    let p = style::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::click());
    let ht = style::hover_t(ui, &resp);
    let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), active, 0.16);
    if on > 0.0 {
        let (from, to) = style::primary_gradient(dark);
        style::gradient_rect(ui.painter(), rect, 10.0, from.gamma_multiply(on), to.gamma_multiply(on));
    } else if ht > 0.0 {
        ui.painter().rect_filled(rect, 10.0, style::mix(Color32::TRANSPARENT, p.sidebar_selected, ht));
    }
    let color = style::mix(style::mix(p.muted_fg, p.fg, ht), p.primary_fg, on);
    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.center(), egui::vec2(20.0, 20.0)), icon, color);
    resp.on_hover_text(tip)
}

#[allow(dead_code)]
fn mascot_header_pill(ui: &mut egui::Ui, label: &str, on: bool) -> egui::Response {
    let p = style::palette(ui);
    let font = egui::FontId::new(12.5, if on { style::sb() } else { egui::FontFamily::Proportional });
    let text_color = if on { p.fg } else { p.muted_fg };
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, text_color);
    let w = 24.0 + galley.size().x + 18.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 26.0), egui::Sense::click());
    let fill = if on {
        if resp.hovered() { p.accent.gamma_multiply(0.18) } else { p.accent_soft }
    } else if resp.hovered() {
        p.sidebar_hover
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if on {
        Stroke::new(1.0, p.accent.gamma_multiply(0.55))
    } else if resp.hovered() {
        Stroke::new(1.0, p.border_strong)
    } else {
        Stroke::new(1.0, p.border)
    };
    ui.painter().rect_filled(rect, 8.0, fill);
    ui.painter().rect_stroke(rect, 8.0, stroke, egui::StrokeKind::Inside);
    let ic_color = if on { p.accent } else if resp.hovered() { p.fg } else { p.muted_fg };
    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 14.0, rect.center().y), egui::vec2(14.0, 14.0)), Icon::SPARKLES, ic_color);
    ui.painter().galley(egui::pos2(rect.left() + 24.0, rect.center().y - galley.size().y / 2.0), galley, text_color);
    let dot_c = egui::pos2(rect.right() - 10.0, rect.center().y);
    ui.painter().circle_filled(dot_c, 3.0, if on { p.accent } else { p.border_strong });
    resp
}

#[allow(dead_code)]
/// The sidebar's "Local" status pill: rounded container with laptop icon & emerald halo dot.
fn local_chip(ui: &mut egui::Ui, label: &str) {
    let p = style::palette(ui);
    let galley = ui.painter().layout_no_wrap(label.to_string(), egui::FontId::new(12.0, style::sb()), p.sidebar_fg);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(galley.size().x + 42.0, 26.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 8.0, p.secondary);
    ui.painter().rect_stroke(rect, 8.0, Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
    let c = egui::pos2(rect.left() + 14.0, rect.center().y);
    icons::paint(ui.painter(), egui::Rect::from_center_size(c, egui::vec2(14.0, 14.0)), Icon::LAPTOP, p.sidebar_muted);
    ui.painter().circle_filled(c + egui::vec2(6.5, 4.5), 4.5, p.ok.gamma_multiply(0.24));
    ui.painter().circle(c + egui::vec2(6.5, 4.5), 2.8, p.ok, Stroke::new(1.2, p.secondary));
    ui.painter().galley(egui::pos2(rect.left() + 28.0, rect.center().y - galley.size().y / 2.0), galley, p.sidebar_fg);
}

/// The temporary-chat toggle of the header (orange when on).
fn temp_button(ui: &mut egui::Ui, tip: &str, on: bool) -> egui::Response {
    let p = style::palette(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, p.sidebar_hover);
    }
    let color = if on {
        p.accent
    } else if resp.hovered() {
        p.fg
    } else {
        p.muted_fg
    };
    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)), Icon::TIMER, color);
    resp.on_hover_text(tip)
}

/// The header's context-window chip: a ring and the percentage.
fn context_chip(ui: &mut egui::Ui, frac: f32, label: &str, on: bool) -> egui::Response {
    let p = style::palette(ui);
    let galley = ui.painter().layout_no_wrap(label.to_string(), egui::FontId::proportional(12.0), p.muted_fg);
    let w = 28.0 + if label.is_empty() { 0.0 } else { galley.size().x + 4.0 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 24.0), egui::Sense::click());
    if on || resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, if on { p.sidebar_selected } else { p.sidebar_hover });
    }
    let color = if frac >= 0.9 {
        p.danger
    } else if frac >= 0.7 {
        p.warn
    } else {
        p.accent
    };
    style::paint_ring(ui.painter(), egui::pos2(rect.left() + 14.0, rect.center().y), 6.0, frac, color, p.rail);
    if !label.is_empty() {
        ui.painter().galley(egui::pos2(rect.left() + 26.0, rect.center().y - galley.size().y / 2.0), galley, p.muted_fg);
    }
    resp
}

/// The activity rail's column: a vertical line with a round node and an icon.
fn rail_node(ui: &mut egui::Ui, icon: Icon, icon_color: Color32, node_stroke: Color32, height: f32) {
    rail_node_with(ui, icon, icon_color, node_stroke, false, height);
}

/// A step's mark on the activity rail: its icon on the line, which is masked
/// behind it. A failed step gets a red ring; a running one an orange arc that
/// turns around the icon (the step's state lives on its mark, not in a
/// spinner at the end of the row).
fn rail_node_with(ui: &mut egui::Ui, icon: Icon, icon_color: Color32, node_stroke: Color32, spin: bool, height: f32) {
    let p = style::palette(ui);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, height), egui::Sense::hover());
    let c = rect.center();
    let gap = ui.spacing().item_spacing.y / 2.0 + 1.0;
    ui.painter().vline(c.x, (rect.top() - gap)..=(rect.bottom() + gap), Stroke::new(1.0, p.rail));
    let ring = if node_stroke == p.rail || spin { Stroke::NONE } else { Stroke::new(1.0, node_stroke) };
    ui.painter().circle(c, 11.0, p.bg, ring);
    if spin {
        // A third of a circle, one turn every 0.9 s.
        let a0 = if style::motion() { (ui.input(|i| i.time) / 0.9).fract() as f32 * std::f32::consts::TAU } else { 0.0 };
        let pts: Vec<egui::Pos2> = (0..=16).map(|k| {
            let a = a0 + k as f32 / 16.0 * std::f32::consts::TAU / 3.0;
            c + egui::vec2(a.cos(), a.sin()) * 10.5
        }).collect();
        ui.painter().circle_stroke(c, 10.5, Stroke::new(1.0, p.rail));
        ui.painter().add(egui::Shape::line(pts, Stroke::new(1.6, p.accent)));
        if style::motion() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        }
    }
    icons::paint(ui.painter(), egui::Rect::from_center_size(c, egui::vec2(16.0, 16.0)), icon, icon_color);
}

/// The folded row of a group of steps: the newest tool icons, a line of
/// what goes on or was done, how many steps the rules stopped or failed
/// (`badges`: words, their colour, the fill), how long it took, and a chevron
/// that turns as it opens. Its fill and border ease on hover.
fn activity_header(ui: &mut egui::Ui, tool_icons: &[Icon], title: egui::text::LayoutJob, badges: &[(String, Color32, Color32)], took: Option<&str>, openness: f32) -> egui::Response {
    let p = style::palette(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    // For screen readers: a button named by its line.
    let name = title.text.clone();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &name));
    let ht = style::hover_t(ui, &resp);
    ui.painter().rect_filled(rect, 10.0, style::mix(p.card, p.sidebar_hover, ht));
    ui.painter().rect_stroke(rect, 10.0, Stroke::new(1.0, style::mix(p.border, p.border_strong, ht)), egui::StrokeKind::Inside);
    let y = rect.center().y;
    let mut x = rect.left() + 12.0;
    for ic in tool_icons {
        let box_r = egui::Rect::from_center_size(egui::pos2(x + 6.0, y), egui::vec2(20.0, 20.0));
        ui.painter().rect_filled(box_r, 6.0, p.secondary);
        icons::paint(ui.painter(), egui::Rect::from_center_size(box_r.center(), egui::vec2(13.0, 13.0)), *ic, p.muted_fg);
        x += 23.0;
    }
    x += 4.0;
    // The right end: how long, then the chevron.
    let mut right = rect.right() - 30.0;
    if let Some(took) = took {
        let g = ui.painter().layout_no_wrap(took.to_string(), egui::FontId::proportional(12.0), p.muted_fg);
        right -= g.size().x;
        ui.painter().galley(egui::pos2(right, y - g.size().y / 2.0), g, p.muted_fg);
        right -= 10.0;
    }
    let badges: Vec<_> = badges.iter().map(|(words, color, fill)| (ui.painter().layout_no_wrap(words.clone(), egui::FontId::new(11.5, style::sb()), *color), *color, *fill)).collect();
    let badge_w: f32 = badges.iter().map(|(g, ..)| g.size().x + 14.0 + 8.0).sum();
    let mut title = title;
    title.wrap = egui::text::TextWrapping { max_width: (right - x - badge_w).max(40.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    let galley = ui.painter().layout_job(title);
    let gw = galley.size().x;
    ui.painter().galley(egui::pos2(x, y - galley.size().y / 2.0), galley, p.body);
    x += gw + 8.0;
    for (g, color, fill) in badges {
        let br = egui::Rect::from_min_size(egui::pos2(x, y - 9.5), egui::vec2(g.size().x + 14.0, 19.0));
        ui.painter().rect_filled(br, 9.5, fill);
        x += br.width() + 8.0;
        ui.painter().galley(egui::pos2(br.center().x - g.size().x / 2.0, br.center().y - g.size().y / 2.0), g, color);
    }
    // The chevron turns as the group opens.
    style::paint_chevron(ui.painter(), egui::pos2(rect.right() - 16.0, y), 14.0, openness, style::mix(p.muted_fg, p.fg, ht));
    resp
}

/// A user message card with a subtle border and soft shadow.
fn bubble(ui: &mut egui::Ui, fill: Color32, add: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    let p = *style::palette(ui);
    let dark = ui.visuals().dark_mode;
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, if dark { p.border } else { p.border_strong.gamma_multiply(0.6) }))
        .corner_radius(14)
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, add)
        .response
}

#[allow(clippy::too_many_arguments)]
/// A file the AI attached: its name, a play button for audio, and where it is.
/// It is drawn in every frame, and any answer with such a line in it gets one: so
/// nothing here waits for a disk, and a file on another machine is not looked for
/// before a click ([`platform::place_of`]). The card says which machine it is.
fn attachment_card(ui: &mut egui::Ui, path: &str, t: &Tr) {
    let p = *style::palette(ui);
    let file = std::path::Path::new(path);
    let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string());
    let audio = crate::audio_file::is_audio(path);
    let seen = ui.is_rect_visible(egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 46.0)));
    let (there, machine) = match platform::place_of(path) {
        platform::Place::Here => (platform::FILES.there(path, seen, ui.ctx()), None),
        platform::Place::Machine(name) => (true, Some(name)),
        platform::Place::Device => (false, None),
    };
    egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(12.0).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if audio && there {
                let playing = crate::audio_file::is_playing(path);
                let (icon, tip) = if playing { (Icon::STOP, t.file_stop) } else { (Icon::PLAY, t.file_play) };
                if style::icon_button_sized(ui, icon, tip, 30.0, playing).clicked() {
                    if playing {
                        crate::audio_file::stop();
                    } else if !crate::audio_file::play(path) {
                        platform::reveal(path);
                    }
                }
                if playing {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
                }
            } else {
                icons::show(ui, Icon::PAPERCLIP, 16.0, p.muted_fg);
            }
            if let Some(machine) = &machine {
                ui.add(egui::Label::new(RichText::new(t.file_on.replace("{x}", machine)).size(12.0).color(p.muted_fg)).truncate());
            }
            ui.add(egui::Label::new(RichText::new(&name).size(13.5).color(if there { p.fg } else { p.muted_fg })).truncate()).on_hover_text(path);
            if !there {
                ui.label(RichText::new(t.file_gone).size(12.0).color(p.muted_fg));
                // As high as with its buttons: that it is gone is often known a
                // moment after the card is drawn, and nothing should jump.
                ui.allocate_space(egui::vec2(0.0, if audio { 30.0 } else { 28.0 }));
            } else if style::icon_button(ui, Icon::FOLDER_OPEN, t.file_show).clicked() {
                platform::reveal(path);
            }
        });
    });
}

/// How long new items take to fade in.
const APPEAR_SECS: f64 = 0.22;

/// "12 giây", "3 phút 05 giây" / "12s", "3m 05s".
fn elapsed_label(t: &Tr, d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        t.elapsed_s.replace("{s}", &secs.to_string())
    } else {
        t.elapsed_m.replace("{m}", &(secs / 60).to_string()).replace("{s}", &format!("{:02}", secs % 60))
    }
}

/// How much of a streamed answer to show this frame, as a byte length of
/// `text`, and whether more is to come. A stream arrives in bursts; on
/// screen the words flow at a steady pace instead (as assistant-ui and the
/// AI SDK pace them): at least 200 characters a second, and fast enough
/// that whatever has arrived is shown within a quarter of a second (a tenth
/// once the stream has ended), so the screen is never far behind the model.
/// The cut falls between words, so no word grows letter by letter and jumps
/// to the next line. `entry` is (characters shown, time of the last frame).
fn reveal_cut(entry: &mut (f32, f64), text: &str, streaming: bool, now: f64) -> (usize, bool) {
    let total = text.chars().count() as f32;
    let dt = (now - entry.1).clamp(0.0, 0.1) as f32;
    entry.1 = now;
    if entry.0 >= total {
        entry.0 = total;
        return (text.len(), false);
    }
    let backlog = total - entry.0;
    let drain = if streaming { 0.25 } else { 0.1 };
    entry.0 = (entry.0 + (backlog / drain).max(200.0) * dt).min(total);
    if entry.0 >= total {
        return (text.len(), false);
    }
    let end = text.char_indices().nth(entry.0 as usize).map(|(b, _)| b).unwrap_or(text.len());
    // Between words, but never before the first one (an answer may begin
    // with a space or a line break).
    let cut = match text[..end].rfind(char::is_whitespace) {
        Some(i) if !text[..i].trim().is_empty() => i,
        _ => end,
    };
    (cut, true)
}

/// Whether these are steps of an answer. Those of a command the user runs himself
/// behind `!` are not: it goes on beside the chat, and an answer that is read aloud
/// meanwhile is read to its end.
fn of_an_answer(steps: &[ToolEventInfo]) -> bool {
    steps.first().is_some_and(|s| !crate::thread::is_own(s))
}

/// An answer as it is shown and copied: without tags such as `[laughs]`, which are
/// for the voice. (Also where none is set up: old answers hold them long after the
/// sign-in is gone. Other words in brackets are the answer's own.)
fn shown_words(text: &str) -> std::borrow::Cow<'_, str> {
    punibot_core::tts::strip_audio_tags(text)
}

#[allow(clippy::too_many_arguments)]
fn draw_item(
    ui: &mut egui::Ui,
    item: &Item,
    show_brand: bool,
    logo: Option<egui::TextureId>,
    cache: &mut CommonMarkCache,
    t: &Tr,
    st: &crate::steps::StepsTr,
    show_reasoning: bool,
    open_settings: &mut bool,
) -> Option<egui::Rect> {
    let p = style::palette(ui);
    match item {
        Item::User { text, attachments, .. } => {
            ui.add_space(12.0);
            let bubble_rect = ui
                .with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    let avail = ui.available_width();
                    let max_w = if avail >= 320.0 { (avail - 96.0).min(avail * 0.78) } else { avail * 0.78 };
                    ui.set_max_width(max_w);
                    bubble(ui, p.bubble, |ui| {
                        // The bubble hugs its text instead of spanning the column.
                        if attachments.is_empty() && !text.is_empty() {
                            let w = ui.painter().layout(text.clone(), egui::FontId::proportional(15.0), p.body, ui.available_width()).size().x;
                            ui.set_max_width(w.ceil() + 1.0);
                        }
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            if !text.is_empty() {
                                ui.add(egui::Label::new(RichText::new(text).size(15.0)).wrap());
                            }
                            for a in attachments {
                                let name = std::path::Path::new(a).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| a.clone());
                                ui.horizontal(|ui| {
                                    icons::show(ui, Icon::PAPERCLIP, 15.0, p.muted_fg);
                                    ui.label(RichText::new(name).size(12.5).color(p.muted_fg)).on_hover_text(a);
                                });
                            }
                        });
                    })
                    .rect
                })
                .inner;
            Some(bubble_rect)
        }
        Item::Assistant { text, streaming, .. } => {
            ui.add_space(10.0);
            if show_brand {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if let Some(tid) = logo {
                        ui.add(egui::Image::new((tid, egui::vec2(18.0, 18.0))).corner_radius(5.0));
                    }
                    ui.label(style::strong("PUNI", 12.5).color(p.muted_fg));
                });
                ui.add_space(4.0);
            }
            ui.scope(|ui| {
                ui.style_mut().override_font_id = None;
                ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(15.0));
                ui.spacing_mut().item_spacing.y = 9.0;
                // A row of wrapped text is as tall as a line of it (the app's
                // 32 px control height pushed the first line of a list item
                // below its number).
                ui.spacing_mut().interact_size.y = 22.0;
                // Files get a card.
                let (body, files) = crate::thread::split_attachments(text);
                if !body.trim().is_empty() {
                    CommonMarkViewer::new().show(ui, cache, &crate::md_links::drawable(&shown_words(&body)));
                }
                for f in &files {
                    attachment_card(ui, f, t);
                }
            });
            if *streaming && text.is_empty() {
                style::thinking(ui, t.thinking_label, None);
            }
            None
        }
        Item::Reasoning { text, streaming, ms, .. } => {
            // Hidden, or emptied by a retry that did not think again.
            if !show_reasoning || (text.is_empty() && !*streaming) {
                return None;
            }
            // Open while the model thinks, so its thought can be watched;
            // folded once it is done, unless the user opened or closed it.
            let id = ui.scope_id().with("reasoning-open");
            let chosen_id = id.with("chosen");
            let chosen: Option<bool> = ui.data(|d| d.get_temp(chosen_id));
            let mut fold = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, *streaming);
            let want = chosen.unwrap_or(*streaming);
            if fold.is_open() != want {
                fold.set_open(want);
            }
            let openness = fold.openness(ui.ctx());
            let clicked = ui
                .horizontal(|ui| {
                    rail_node(ui, Icon::LIGHTBULB, if *streaming { p.accent } else { p.muted_fg }, p.rail, 26.0);
                    let r = if *streaming {
                        let (job, next) = style::shimmer_job(ui, t.thinking_label, egui::FontId::proportional(13.0), p.muted_fg, p.fg);
                        ui.ctx().request_repaint_after(next);
                        ui.add(egui::Label::new(job).selectable(false).sense(egui::Sense::click()))
                    } else {
                        let label = if *ms >= 2_000 { t.thought_for.replace("{d}", &elapsed_label(t, std::time::Duration::from_millis(*ms as u64))) } else { t.thought.to_string() };
                        ui.add(egui::Label::new(RichText::new(label).size(13.0).color(p.muted_fg)).selectable(false).sense(egui::Sense::click()))
                    };
                    let (cr, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                    style::paint_chevron(ui.painter(), cr.center(), 13.0, openness, p.muted_fg);
                    r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                })
                .inner;
            if clicked {
                let open = fold.is_open();
                ui.data_mut(|d| d.insert_temp(chosen_id, !open));
                fold.set_open(!open);
            }
            fold.show_body_unindented(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(28.0);
                    let resp = egui::Frame::new()
                        .fill(p.secondary)
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            // A live thought is a window that follows its own end.
                            egui::ScrollArea::vertical().id_salt("reasoning-body").max_height(if *streaming { 200.0 } else { 320.0 }).stick_to_bottom(*streaming).show(ui, |ui| {
                                ui.add(egui::Label::new(RichText::new(text).size(12.8).color(p.muted_fg)).wrap());
                            });
                        })
                        .response
                        .rect;
                    ui.painter().rect_filled(
                        egui::Rect::from_min_max(egui::pos2(resp.left() + 1.0, resp.top() + 6.0), egui::pos2(resp.left() + 3.5, resp.bottom() - 6.0)),
                        1.5,
                        p.accent.gamma_multiply(0.7),
                    );
                });
            });
            None
        }
        Item::Tool { name, hint, status, started_ms, ended_ms, .. } => {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let ran_ms = match status {
                ToolStatus::Running if *started_ms > 0 => now_ms - started_ms,
                _ if *started_ms > 0 && *ended_ms >= *started_ms => ended_ms - started_ms,
                _ => 0,
            };
            // Quick steps never blink: the arc turns only after 0.3 s.
            let spin = *status == ToolStatus::Running && (*started_ms == 0 || ran_ms >= 300);
            if *status == ToolStatus::Running && !spin {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis((300 - ran_ms).max(16) as u64));
            }
            let (icon_color, stroke) = match status {
                ToolStatus::Running => (p.body, p.rail),
                ToolStatus::Done => (p.muted_fg, p.rail),
                ToolStatus::Error => (p.danger, p.danger),
                ToolStatus::Stopped => (p.warn, p.warn),
            };
            let icon = if *status == ToolStatus::Stopped { Icon::SHIELD_CHECK } else { icons::for_tool(name) };
            let step = crate::steps::describe(name, hint, st);
            // How long it took, when that says something (2 s or more); a
            // running step counts up.
            let took = (ran_ms >= 2_000 && !matches!(status, ToolStatus::Error | ToolStatus::Stopped)).then(|| elapsed_label(t, std::time::Duration::from_millis(ran_ms as u64)));
            if *status == ToolStatus::Running && ran_ms >= 1_000 {
                style::repaint_next_second(ui.ctx(), std::time::Duration::from_millis(ran_ms as u64));
            }
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                rail_node_with(ui, icon, icon_color, stroke, spin, 26.0);
                let tail = if took.is_some() { 72.0 } else { 0.0 };
                let room = (ui.available_width() - tail).max(40.0);
                // What is done, then to what in a quieter grey; the call itself
                // is in the tooltip.
                let verb_color = if *status == ToolStatus::Error { p.danger } else { p.body };
                let mut job = egui::text::LayoutJob::default();
                job.append(&step.verb, 0.0, egui::TextFormat { font_id: egui::FontId::proportional(13.5), color: verb_color, ..Default::default() });
                if !step.target.is_empty() {
                    let font = if step.code { egui::FontId::monospace(12.5) } else { egui::FontId::proportional(13.5) };
                    job.append(&step.target, 7.0, egui::TextFormat { font_id: font, color: p.muted_fg, valign: egui::Align::Center, ..Default::default() });
                }
                job.wrap = egui::text::TextWrapping { max_width: room, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                let tip = if hint.is_empty() { name.as_str() } else { hint.as_str() };
                ui.allocate_ui_with_layout(egui::vec2(room, 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    // (In a row a label takes the job's own width for none, and a long
                    // command would push everything below it out of the window.)
                    ui.add(egui::Label::new(job).selectable(false).truncate()).on_hover_text(tip);
                });
                if let Some(took) = &took {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(took).size(12.0).color(p.muted_fg.gamma_multiply(0.8)));
                    });
                }
            });
            None
        }
        Item::Status { text } => {
            ui.add_space(2.0);
            ui.horizontal_top(|ui| {
                rail_node(ui, Icon::INFO, p.muted_fg, p.rail, 26.0);
                ui.vertical(|ui| {
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(text).size(12.5).color(p.muted_fg)).wrap());
                });
            });
            None
        }
        Item::FileEdit { summary, path, diff, added, removed } => {
            let (added, removed) = (*added, *removed);
            // The diff unfolds smoothly under the file's row.
            let id = ui.scope_id().with("diff-open");
            let mut fold = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
            let open = fold.is_open();
            let mut toggle = false;
            ui.add_space(4.0);
            egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(8).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    icons::show(ui, Icon::FILE_TEXT, 16.0, p.accent);
                    let file = std::path::Path::new(path.as_str()).file_name().map(|n| n.to_string_lossy().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| summary.clone());
                    let room = ui.available_width() - 180.0;
                    ui.allocate_ui_with_layout(egui::vec2(room.max(60.0), 24.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(style::strong(file, 13.5).color(p.fg)).truncate()).on_hover_text(if path.is_empty() { summary.as_str() } else { path.as_str() });
                    });
                    let (plus, minus) = crate::diffs::diff_stat(added, removed);
                    if added > 0 {
                        style::badge(ui, &plus, p.ok, p.ok.gamma_multiply(0.14));
                    }
                    if removed > 0 {
                        style::badge(ui, &minus, p.danger, p.danger.gamma_multiply(0.14));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !diff.is_empty() && style::icon_button_sized(ui, if open { Icon::CHEVRON_DOWN } else { Icon::CHEVRON_RIGHT }, t.show_diff, 26.0, open).clicked() {
                            toggle = true;
                        }
                        if !path.is_empty() && style::icon_button_sized(ui, Icon::EXTERNAL, t.open_file, 26.0, false).on_hover_text(path).clicked() {
                            platform::open_file(path);
                        }
                    });
                });
                if toggle {
                    fold.set_open(!open);
                }
                if !diff.is_empty() {
                    fold.show_body_unindented(ui, |ui| {
                        ui.add_space(6.0);
                        crate::diffs::diff_view(ui, diff);
                    });
                }
            });
            None
        }
        Item::Asked { answers, words, outcome, .. } => {
            ui.add_space(8.0);
            egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(12).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    icons::show(ui, Icon::HELP, 16.0, p.muted_fg);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let nothing = match outcome.as_str() {
                            "timeout" => t.ask_timeout,
                            "stopped" => t.ask_stopped,
                            _ => t.ask_dismissed,
                        };
                        for (i, a) in answers.iter().enumerate() {
                            if i > 0 {
                                ui.add_space(6.0);
                            }
                            ui.add(egui::Label::new(RichText::new(&a.question).size(13.0).color(p.muted_fg)).wrap());
                            for line in [a.picked.join(", "), a.own_words.clone()].iter().filter(|l| !l.is_empty()) {
                                ui.add(egui::Label::new(RichText::new(line).size(14.5).color(p.fg)).wrap());
                            }
                            if a.picked.is_empty() && a.own_words.is_empty() && words.is_empty() {
                                ui.label(RichText::new(nothing).size(13.0).color(p.muted_fg));
                            }
                        }
                        if !words.is_empty() {
                            ui.add_space(3.0);
                            ui.add(egui::Label::new(RichText::new(words).size(14.5).color(p.fg)).wrap());
                        }
                    });
                });
            });
            None
        }
        Item::Plan { plan, outcome, remarks } => {
            // An older version folds away once a new one is being written.
            // It unfolds and folds smoothly; the user's own choice holds.
            let id = ui.scope_id().with("plan-open");
            let chosen_id = id.with("chosen");
            let chosen: Option<bool> = ui.data(|d| d.get_temp(chosen_id));
            let default_open = outcome != "keep_planning";
            let mut fold = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, default_open);
            let want = chosen.unwrap_or(default_open);
            if fold.is_open() != want {
                fold.set_open(want);
            }
            let open = fold.is_open();
            ui.add_space(12.0);
            egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(12).inner_margin(egui::Margin { left: 16, right: 12, top: 10, bottom: 12 }).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 28.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if style::icon_button(ui, if open { Icon::CHEVRON_DOWN } else { Icon::CHEVRON_RIGHT }, "").clicked() {
                        ui.data_mut(|d| d.insert_temp(chosen_id, !open));
                    }
                    if !plan.path.is_empty() && style::icon_button(ui, Icon::EXTERNAL, t.plan_open_file).clicked() {
                        platform::open_file(&plan.path);
                    }
                    if style::icon_button(ui, Icon::COPY, t.copy).clicked() {
                        ui.ctx().copy_text(plan.plan.clone());
                    }
                    let (text, fg, bg) = match outcome.as_str() {
                        "" => (t.plan_waiting, p.muted_fg, p.secondary),
                        "keep_planning" => (t.plan_changing, p.muted_fg, p.secondary),
                        _ => (t.plan_started, p.ok, p.ok.gamma_multiply(0.14)),
                    };
                    ui.add_space(4.0);
                    style::badge(ui, text, fg, bg);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        icons::show(ui, Icon::PLAN, 16.0, p.muted_fg);
                        ui.add(egui::Label::new(style::strong(&plan.title, 15.0).color(p.fg)).truncate()).on_hover_text(&plan.title);
                    });
                });
                fold.show_body_unindented(ui, |ui| {
                    style::row_rule(ui);
                    if plan.plan.starts_with('#') {
                        // A heading brings its own space along.
                        ui.add_space(-14.0);
                    }
                    ui.scope(|ui| {
                        // Headings a step smaller than in an answer: the title is above them.
                        ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.5));
                        ui.style_mut().text_styles.insert(egui::TextStyle::Heading, egui::FontId::new(17.5, style::sb()));
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui.spacing_mut().interact_size.y = 22.0;
                        CommonMarkViewer::new().show(ui, cache, &crate::md_links::drawable(&plan.plan));
                    });
                });
                if !remarks.is_empty() {
                    style::row_rule(ui);
                    ui.horizontal_top(|ui| {
                        icons::show(ui, Icon::CORNER_DOWN_RIGHT, 16.0, p.muted_fg);
                        ui.add(egui::Label::new(RichText::new(remarks).size(14.0).color(p.body)).wrap());
                    });
                }
            });
            None
        }
        Item::TurnDone { worked_ms, at_ms, stopped } => {
            // The end of the work, said once and quietly: how long, and when.
            let took = elapsed_label(t, std::time::Duration::from_millis((*worked_ms).max(0) as u64));
            let what = if *stopped { t.stopped_after.replace("{d}", &took) } else { t.worked_for.replace("{d}", &took) };
            let when = chrono::DateTime::from_timestamp_millis(*at_ms).map(|d| d.with_timezone(&chrono::Local));
            let when = when.map(|d| if d.date_naive() == chrono::Local::now().date_naive() { d.format("%H:%M").to_string() } else { d.format("%d/%m %H:%M").to_string() });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                icons::show(ui, if *stopped { Icon::STOP } else { Icon::CHECK }, 14.0, p.muted_fg.gamma_multiply(0.8));
                let line = match when {
                    Some(w) if *at_ms > 0 => format!("{what} · {w}"),
                    _ => what,
                };
                ui.label(RichText::new(line).size(12.5).color(p.muted_fg));
            });
            None
        }
        Item::Notice { text } => {
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(p.secondary)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(16, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.vertical(|ui| {
                            ui.add_space(2.0);
                            icons::show(ui, Icon::INFO, 16.0, p.muted_fg);
                        });
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width());
                            ui.style_mut().override_font_id = None;
                            ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
                            ui.style_mut().text_styles.insert(egui::TextStyle::Heading, egui::FontId::new(15.5, style::sb()));
                            ui.spacing_mut().item_spacing.y = 5.5;
                            ui.spacing_mut().interact_size.y = 20.0;
                            CommonMarkViewer::new().show(ui, cache, &crate::md_links::drawable(text));
                        });
                    });
                });
            None
        }
        Item::Error { text } => {
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(p.danger_bg)
                .stroke(Stroke::new(1.0, p.danger.gamma_multiply(0.3)))
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(16, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.vertical(|ui| {
                            ui.add_space(2.0);
                            icons::show(ui, Icon::ALERT, 16.0, p.danger);
                        });
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(RichText::new(format!("{}: {text}", t.error)).color(p.danger)).wrap());
                            if text.contains("API key") && style::pill_with(ui, Some(Icon::SETTINGS), t.open_settings, true, false).clicked() {
                                *open_settings = true;
                            }
                        });
                    });
                });
            None
        }
    }
}

impl eframe::App for PunibotApp {
    /// What shows where no panel painted (eframe's default is almost black):
    /// the page's own colour, in either theme.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    /// Debug builds, for looking at a window that is not under the real
    /// mouse or keyboard: `PUNIBOT_DEV_HOVER=x,y` keeps the pointer at a
    /// point; `PUNIBOT_DEV_CLICKS="4:x,y;5.5:x,y:r"` clicks (`:r` = right
    /// button) at those seconds after start; `PUNIBOT_DEV_TYPE=text` with
    /// `PUNIBOT_DEV_TYPE_AT=seconds` types into whatever has the focus then;
    /// `PUNIBOT_DEV_KEYS="5:Tab;5.5:2;6:Enter"` presses keys (egui's names).
    #[cfg(debug_assertions)]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Mutex, OnceLock};
        let now = raw.time.unwrap_or(0.0);
        let point = |v: &str| v.split_once(',').and_then(|(x, y)| Some(egui::pos2(x.trim().parse().ok()?, y.trim().parse().ok()?)));
        let hover = std::env::var("PUNIBOT_DEV_HOVER").ok().and_then(|v| point(&v));
        // (time, where, right button, 0 = waiting / 1 = pressed / 2 = done)
        static CLICKS: OnceLock<Mutex<Vec<(f64, egui::Pos2, bool, u8)>>> = OnceLock::new();
        let clicks = CLICKS.get_or_init(|| {
            let spec = std::env::var("PUNIBOT_DEV_CLICKS").unwrap_or_default();
            Mutex::new(
                spec.split(';')
                    .filter_map(|c| {
                        let mut parts = c.split(':');
                        let at = parts.next()?.trim().parse().ok()?;
                        let pos = point(parts.next()?)?;
                        Some((at, pos, parts.next() == Some("r"), 0))
                    })
                    .collect(),
            )
        });
        // "5:Enter", or with Ctrl held: "5:ctrl+Slash".
        static KEYS: OnceLock<Mutex<Vec<(f64, Key, egui::Modifiers)>>> = OnceLock::new();
        let keys = KEYS.get_or_init(|| {
            let spec = std::env::var("PUNIBOT_DEV_KEYS").unwrap_or_default();
            Mutex::new(
                spec.split(';')
                    .filter_map(|k| {
                        let (at, name) = k.split_once(':')?;
                        let (mods, name) = match name.trim().strip_prefix("ctrl+") {
                            Some(rest) => (egui::Modifiers::COMMAND, rest),
                            None => (egui::Modifiers::NONE, name.trim()),
                        };
                        Some((at.trim().parse().ok()?, Key::from_name(name)?, mods))
                    })
                    .collect(),
            )
        });
        let mut keys = keys.lock().unwrap();
        let mut clicks = clicks.lock().unwrap();
        let scripted = hover.is_some() || !clicks.is_empty() || ["PUNIBOT_DEV_TYPE", "PUNIBOT_DEV_KEYS", "PUNIBOT_DEV_SCROLL"].iter().any(|v| std::env::var(v).is_ok());
        if !scripted {
            return;
        }
        // Frames for the script until its last step (plus a second), then the
        // app idles as it would (to measure what it redraws by itself).
        static LAST_STEP: OnceLock<f64> = OnceLock::new();
        let last_step = *LAST_STEP.get_or_init(|| {
            let times = |var: &str, sep: char| -> Vec<f64> {
                std::env::var(var).unwrap_or_default().split(sep).filter_map(|e| e.split(':').next()?.trim().parse().ok()).collect()
            };
            let typed: f64 = std::env::var("PUNIBOT_DEV_TYPE_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(6.0);
            [times("PUNIBOT_DEV_CLICKS", ';'), times("PUNIBOT_DEV_KEYS", ';'), times("PUNIBOT_DEV_TYPES", '|'), times("PUNIBOT_DEV_SCROLL", ';'), vec![typed]].concat().into_iter().fold(0.0, f64::max)
        });
        if now < last_step + 1.0 {
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
        }
        raw.events.retain(|e| !matches!(e, egui::Event::PointerGone | egui::Event::PointerMoved(_)));
        if let Some(i) = keys.iter().position(|(at, _, _)| now >= *at) {
            let (_, key, modifiers) = keys.remove(i);
            raw.focused = true;
            for pressed in [true, false] {
                raw.events.push(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers });
            }
        }
        // "7:x,y:-400": the wheel at x,y at that second, 400 points down.
        static WHEELS: OnceLock<Mutex<Vec<(f64, egui::Pos2, f32)>>> = OnceLock::new();
        let wheels = WHEELS.get_or_init(|| {
            let spec = std::env::var("PUNIBOT_DEV_SCROLL").unwrap_or_default();
            Mutex::new(
                spec.split(';')
                    .filter_map(|w| {
                        let mut parts = w.split(':');
                        Some((parts.next()?.trim().parse().ok()?, point(parts.next()?)?, parts.next()?.trim().parse().ok()?))
                    })
                    .collect(),
            )
        });
        let wheel = {
            let mut w = wheels.lock().unwrap();
            w.iter().position(|(at, _, _)| now >= *at).map(|i| w.remove(i))
        };
        if let Some((_, pos, dy)) = wheel {
            raw.events.push(egui::Event::PointerMoved(pos));
            raw.events.push(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, dy), modifiers: Default::default(), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown });
        }
        let mut pointer = hover;
        for (at, pos, right, stage) in clicks.iter_mut() {
            if now < *at || *stage == 2 {
                if *stage == 2 && hover.is_none() {
                    pointer = Some(*pos);
                }
                continue;
            }
            let button = if *right { egui::PointerButton::Secondary } else { egui::PointerButton::Primary };
            raw.events.push(egui::Event::PointerMoved(*pos));
            raw.events.push(egui::Event::PointerButton { pos: *pos, button, pressed: *stage == 0, modifiers: Default::default() });
            *stage += 1;
            return;
        }
        // The pointer stays where it was put; it is moved only when it changes
        // (every event makes egui draw a frame).
        static PUT: Mutex<Option<egui::Pos2>> = Mutex::new(None);
        if let Some(p) = pointer {
            let mut put = PUT.lock().unwrap();
            if *put != Some(p) {
                *put = Some(p);
                raw.events.push(egui::Event::PointerMoved(p));
            }
        }
        if let Ok(text) = std::env::var("PUNIBOT_DEV_TYPE") {
            let at: f64 = std::env::var("PUNIBOT_DEV_TYPE_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(6.0);
            static DONE: AtomicBool = AtomicBool::new(false);
            if now >= at && !DONE.swap(true, Ordering::Relaxed) {
                raw.focused = true;
                raw.events.push(egui::Event::Text(text));
            }
        }
        // More text at later times: PUNIBOT_DEV_TYPES="9:second message|12:third".
        static MORE: OnceLock<Mutex<Vec<(f64, String)>>> = OnceLock::new();
        let more = MORE.get_or_init(|| {
            let spec = std::env::var("PUNIBOT_DEV_TYPES").unwrap_or_default();
            Mutex::new(spec.split('|').filter_map(|e| e.split_once(':').and_then(|(at, text)| Some((at.trim().parse().ok()?, text.to_string())))).collect())
        });
        let mut more = more.lock().unwrap();
        if let Some(i) = more.iter().position(|(at, _)| now >= *at) {
            let (_, text) = more.remove(i);
            raw.focused = true;
            raw.events.push(egui::Event::Text(text));
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // The island follows the app's language and shows banners only when the window is not in front.
        punibot_core::island::set_lang(self.prefs.language.base());
        punibot_core::theme::on_screen(ctx.theme() == egui::Theme::Dark);
        punibot_core::island::set_app_focused(ctx.input(|i| i.viewport().focused.unwrap_or(false) && !i.viewport().minimized.unwrap_or(false)));
        if self.hide_frames > 0 {
            // eframe shows the window after its first frame; hide it again when started with --minimized.
            self.hide_frames -= 1;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.request_repaint();
        }
        if self.place_frames > 0 {
            // On a screen with another scale Windows may have changed its size since.
            self.place_frames -= 1;
            platform::place_window(self.hwnd, self.prefs.window);
            ctx.request_repaint();
        }
        self.handle_events(ctx);
        self.voice_tick(ctx);
        // Every running chat's clock leaves out its waits, seen or not.
        for (chat, clock) in self.running.0.iter_mut() {
            clock.set_waiting(docks::need(chat).is_some());
        }
        // The open chat, on screen in a window in front, has been read.
        if self.page.is_none() && self.settings.is_none() && ctx.input(|i| i.viewport().focused.unwrap_or(false) && !i.viewport().minimized.unwrap_or(false)) {
            self.unread.remove(&self.chat.chat_id);
        }
        // Debug builds: PUNIBOT_DEV_FRAMES=1 writes how many frames were drawn
        // every 5 s, to see that nothing redraws while the app is idle.
        #[cfg(debug_assertions)]
        {
            use std::sync::atomic::AtomicU64;
            static LAST: AtomicU64 = AtomicU64::new(0);
            static AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
            if std::env::var("PUNIBOT_DEV_FRAMES").is_ok() {
                let mut at = AT.lock().unwrap();
                if at.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(5)) {
                    let n = ctx.cumulative_pass_nr();
                    eprintln!("frames in the last 5 s: {} (last asked by {:?})", n - LAST.swap(n, Ordering::Relaxed), ctx.repaint_causes());
                    *at = Some(std::time::Instant::now());
                }
                ctx.request_repaint_after(std::time::Duration::from_secs(5));
            }
        }
        // Debug builds: PUNIBOT_DEV_SHOT="6:C:/x/a.png|9:C:/x/b.png" saves a
        // picture of the window at those seconds, also while it is hidden
        // (`--minimized`), so that nobody at the PC is disturbed.
        #[cfg(debug_assertions)]
        if let Ok(spec) = std::env::var("PUNIBOT_DEV_SHOT") {
            static DONE: Mutex<usize> = Mutex::new(0);
            let mut done = DONE.lock().unwrap();
            let next = spec.split('|').nth(*done).and_then(|s| s.split_once(':')).and_then(|(t, p)| Some((t.trim().parse::<f64>().ok()?, p.to_string())));
            if let Some((at, path)) = next {
                if ctx.input(|i| i.time) >= at {
                    *done += 1;
                    ctx.request_screenshot(move |image| {
                        if let Err(e) = platform::save_png(std::path::Path::new(&path), &image) {
                            eprintln!("dev: {path}: {e}");
                        }
                    });
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        // Windows' "Animation effects": read again every few seconds, so a
        // change there shows without a restart.
        if self.motion_read.is_none_or(|at| at.elapsed() > std::time::Duration::from_secs(5)) {
            self.motion_read = Some(std::time::Instant::now());
            let on = platform::animations_on();
            if on != style::motion() {
                style::set_motion(on);
                ctx.all_styles_mut(|s| s.animation_time = if on { style::ANIMATION_TIME } else { 0.0 });
            }
            // So does what was switched off in Task Manager.
            if let Some(tray) = &self.tray {
                let on = platform::autostart_enabled();
                if tray.items.autostart.is_checked() != on {
                    tray.items.autostart.set_checked(on);
                }
            }
        }
        let dark = match self.prefs.theme {
            ThemeChoice::Dark => true,
            ThemeChoice::Light => false,
            ThemeChoice::System => ctx.theme() == egui::Theme::Dark,
        };
        let running = self.running.contains(&self.chat.chat_id);
        let streaming = self
            .chat
            .thread
            .items
            .iter()
            .rev()
            .take(4)
            .any(|i| matches!(i, Item::Assistant { streaming: true, .. }));
        let typing = self.composer_focused && !self.composer.is_empty();
        // With her on screen the AI says what she feels.
        punibot_core::mood::set_active(self.prefs.mascot_enabled);
        // (Once PUNI quits, the pet that was just stopped is not started again.)
        if !self.quitting && self.mascot.tick_background(ctx, &mut self.prefs, dark, running, streaming, typing) {
            self.prefs.save();
            self.sync_tray_mascot();
        }
        self.handle_close(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The native title bar follows the theme (dark caption; Windows 11
        // also takes the sidebar colour).
        let dark = ui.visuals().dark_mode;
        if self.hwnd == 0 {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = frame.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    self.hwnd = w.hwnd.get();
                    // The island's settings window lives inside ours: never paint over it.
                    platform::clip_children(self.hwnd);
                }
            }
        }
        if self.title_bar_dark != Some(dark) && self.hwnd != 0 {
            let p = style::palette(ui);
            platform::style_title_bar(self.hwnd, dark, [p.bg.r(), p.bg.g(), p.bg.b()], [p.fg.r(), p.fg.g(), p.fg.b()], [p.border.r(), p.border.g(), p.border.b()]);
            self.title_bar_dark = Some(dark);
        }
        if self.settings.is_none() {
            punibot_core::island::embed(None);
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::K)) {
            self.search_open = true;
            self.prefs.sidebar_collapsed = false;
            ctx.memory_mut(|m| m.request_focus(egui::Id::unique("sidebar-search")));
        }
        {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.composer.hash(&mut h);
            let key = (self.composer.len(), h.finish());
            if key != self.last_font_check {
                self.last_font_check = key;
                crate::fonts::ensure_for(&ctx, &self.composer);
            }
        }
        let p = *style::palette(ui);

        // Files dropped onto the window become attachments.
        let dropped: Vec<String> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| punibot_core::workspaces::clean_win_path(f.path())).collect());
        if !dropped.is_empty() && !self.chat.external {
            self.attachments.extend(dropped);
        }
        self.paste_into_chat(&ctx);

        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::N)) {
            self.start_new_chat(false);
        }
        self.shortcuts(&ctx);

        // The sidebar stays on pages and Settings even when folded for the
        // chat view (they have no bar with a button to bring it back).
        if !self.prefs.sidebar_collapsed || self.page.is_some() || self.settings.is_some() {
            egui::Panel::left("sessions")
                .frame(egui::Frame::new().fill(p.sidebar).inner_margin(egui::Margin { left: 8, right: 8, top: 0, bottom: 0 }))
                .show_separator_line(true)
                .default_size(280.0)
                .size_range(224.0..=380.0)
                .show(ui, |ui| self.sidebar(ui));
        }

        if let Some(mut win) = self.settings.take() {
            let t = self.t();
            let mut outcome = None;
            win.set_wake(self.talk.wake_view());
            egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg).inner_margin(egui::Margin { left: 28, right: 28, top: 22, bottom: 16 })).show(ui, |ui| {
                outcome = Some(win.show_page(ui, t, &mut self.prefs, &self.rt, &self.state));
            });
            let mut embed = None;
            if let Some(outcome) = &outcome {
                if let (Some((tab, r)), true) = (&outcome.island, self.hwnd != 0) {
                    let ppp = ctx.pixels_per_point();
                    let px = |v: f32| (v * ppp).round() as i32;
                    embed = Some(punibot_core::island::Embed {
                        parent: self.hwnd,
                        x: px(r.left()),
                        y: px(r.top()),
                        w: px(r.width()),
                        h: px(r.height()),
                        tab: tab.clone(),
                        dark: p.bg.r() < 128,
                        bg: [p.bg.r(), p.bg.g(), p.bg.b()],
                    });
                }
            }
            punibot_core::island::embed(if win.open { embed } else { None });
            if let Some(outcome) = outcome {
                self.sync_tray_mascot();
                if outcome.look_changed {
                    apply_look(&ctx, &self.prefs);
                    self.prefs.save();
                    if let Some(tray) = &self.tray {
                        tray.items.set_language(tr(&self.prefs.language));
                    }
                }
                if outcome.config_saved {
                    self.reload_presets();
                    self.follow_folder();
                    self.talk.reload_config(&self.state);
                }
                if let Some((text, cfg)) = outcome.speak_test.clone() {
                    self.talk.try_voice(&text, cfg);
                }
                if let (Some(a), Some(w)) = (outcome.wake_action, self.talk.wake_listener()) {
                    match a {
                        crate::voice_page::WakeAction::Lesson => w.begin_lesson(),
                        crate::voice_page::WakeAction::CancelLesson => w.cancel_lesson(),
                        crate::voice_page::WakeAction::Forget => w.forget(),
                    }
                }
                if outcome.autostart_changed {
                    if let Some(tr) = &self.tray {
                        tr.items.autostart.set_checked(platform::autostart_enabled());
                    }
                }
            }
            if win.open {
                self.settings = Some(win);
            }
            self.dialogs(&ctx);
            self.draw_mascot(&ctx, dark);
            self.focus_prev = ctx.memory(|m| m.focused());
            self.palette_shown = false;
            return;
        }

        if let Some(page) = self.page {
            let lang = self.prefs.language.clone();
            let mut open_key: Option<String> = None;
            let mut send_to_chat: Option<String> = None;
            egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg).inner_margin(egui::Margin { left: 28, right: 28, top: 22, bottom: 16 })).show(ui, |ui| match page {
                Page::Automations => {
                    self.automations.show(ui, &lang, &self.rt, &self.state);
                    if let Some(key) = self.automations.take_open_chat() {
                        open_key = Some(key);
                    }
                }
                Page::Crew => {
                    let out = self.crew_page.show(
                        ui,
                        &lang,
                        &self.rt,
                        &self.state,
                        &self.chat.scope.project_path,
                    );
                    if out.send_to_chat.is_some() {
                        send_to_chat = out.send_to_chat;
                    }
                }
                Page::Skills => self.skills.show(ui, &lang, &self.rt, &self.state),
                Page::Usage => self.usage.show(ui, &lang, &self.rt, &self.state),
            });
            if let Some(key) = open_key {
                if let Some(s) = self.sessions.iter().find(|s| s.key == key).cloned() {
                    self.open_session(&s);
                } else {
                    self.page = None;
                    self.middle_scroll.cancel();
                    self.open_chat_id(chat_id_of(&key));
                }
            }
            if let Some(cmd) = send_to_chat {
                self.page = None;
                self.settings = None;
                self.middle_scroll.cancel();
                if self.chat.external || self.chat.chat_id.is_empty() {
                    self.start_new_chat(false);
                }
                self.guiding = None;
                self.detached = None;
                self.scroll_to_end = true;
                self.docks.hand_over(&self.chat.chat_id);
                self.chat.thread.push_user_echo(cmd.clone(), Vec::new());
                let input = UserInput {
                    chat_id: self.chat.chat_id.clone(),
                    text: cmd,
                    attachments: vec![],
                    model_preset: self.chat.preset.clone(),
                    voice: false,
                };
                let state = self.state.clone();
                self.rt.spawn(async move {
                    commands::submit(&state, input).await;
                });
                self.mascot.on_user_message();
                ctx.request_repaint();
            }
            self.dialogs(&ctx);
            self.draw_mascot(&ctx, dark);
            self.focus_prev = ctx.memory(|m| m.focused());
            self.palette_shown = false;
            return;
        }

        let empty = self.is_empty_chat();
        egui::Panel::top("chat-header")
            .frame(egui::Frame::new().fill(p.bg).inner_margin(egui::Margin { left: 16, right: 16, top: 8, bottom: 6 }))
            .show_separator_line(!empty)
            .show(ui, |ui| self.header(ui));
        if !self.chat.external && !empty {
            let shown = egui::Panel::bottom("composer")
                .frame(egui::Frame::new().fill(p.bg).inner_margin(egui::Margin { left: 16, right: 16, top: 4, bottom: 8 }))
                .show_separator_line(self.thread_from_end > 2.0)
                .show(ui, |ui| {
                    let width = ui.available_width().min(760.0);
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(width);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            self.todo_dock(ui);
                            self.subagent_dock(ui);
                            self.crew_dock(ui);
                            self.queued_dock(ui);
                            self.needs_dock(ui);
                            self.composer(ui);
                        });
                    });
                });
            // egui places a bottom panel at the height it had in the last frame
            // and lays its contents out downward from there, so in a frame where
            // they change height (the "/" list opens, narrows or closes, a dock
            // comes or goes, a long message is sent) the panel is drawn wrong:
            // shorter leaves a strip at the bottom that nothing paints (it showed
            // as a black flash), taller pushes the composer under the window's
            // edge. That frame is laid out again at once.
            let h = shown.response.rect.height();
            if (h - self.composer_panel_h).abs() > 0.5 {
                self.composer_panel_h = h;
                ctx.request_discard("composer panel changed height");
            }
        }

        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg).inner_margin(egui::Margin::symmetric(16, 0))).show(ui, |ui| {
            self.paint_background(ui);
            if empty && !self.chat.external {
                self.empty_view(ui);
            } else {
                self.thread_view(ui);
            }
        });

        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering {
            egui::Area::new(egui::Id::unique("drop-hint")).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(&ctx, |ui| {
                egui::Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.border)).corner_radius(10).inner_margin(24).show(ui, |ui| {
                    ui.label(RichText::new(self.t().drop_files).size(18.0));
                });
            });
        }

        self.dialogs(&ctx);
        self.draw_mascot(&ctx, dark);
        self.focus_prev = ctx.memory(|m| m.focused());
    }
}

/// Compact clickable pill in `crew_dock`: green dot + `name · cli`.
fn crew_dock_pill(ui: &mut egui::Ui, label: &str, p: &style::Palette) -> egui::Response {
    let font = egui::FontId::proportional(12.5);
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, p.fg);
    let size = egui::vec2(galley.size().x + 28.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let t = style::hover_t(ui, &resp);
    let fill = style::mix(p.card, p.sidebar_hover, t);
    let stroke = style::mix(p.border, p.border_strong, t);
    ui.painter().rect(rect, 8.0, fill, Stroke::new(1.0, stroke), egui::StrokeKind::Inside);
    ui.painter().circle_filled(egui::pos2(rect.left() + 11.0, rect.center().y), 3.0, p.ok);
    ui.painter().galley(
        egui::pos2(rect.left() + 20.0, rect.center().y - galley.size().y / 2.0),
        galley,
        p.fg,
    );
    resp
}

/// A chat that was found: the title (`untitled` when it has none) and, when it
/// was found by its messages, where the words are.
fn hit_row(ui: &mut egui::Ui, hit: &Hit, untitled: &str) -> bool {
    let p = *style::palette(ui);
    let width = (ui.available_width() - 20.0).max(40.0);
    let title = if hit.title.is_empty() { untitled } else { hit.title.as_str() };
    let mut job = egui::text::LayoutJob::simple_singleline(title.to_string(), egui::FontId::proportional(14.0), p.sidebar_fg);
    job.wrap = egui::text::TextWrapping { max_width: width, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    let title = ui.painter().layout_job(job);
    let words = hit.passages.first().map(|passage| {
        let (text, marks) = (&passage.text, &passage.marks);
        // The sidebar is narrow: begin a few words before the first one found.
        let first = marks.first().map_or(0, |m| m.start);
        let mut from = text[..first].char_indices().rev().nth(24).map_or(0, |(i, _)| i);
        if from > 0 {
            from = text[from..first].find(' ').map_or(first, |i| from + i + 1);
        }
        let part = |color| egui::TextFormat { color, font_id: egui::FontId::proportional(12.0), ..Default::default() };
        let mut job = egui::text::LayoutJob::default();
        job.wrap = egui::text::TextWrapping { max_width: width, max_rows: 2, break_anywhere: false, overflow_character: Some('…') };
        let mut at = from;
        for m in marks.iter().filter(|m| m.start >= from) {
            job.append(&text[at..m.start], 0.0, part(p.sidebar_muted));
            job.append(&text[m.clone()], 0.0, part(p.fg));
            at = m.end;
        }
        job.append(&text[at..], 0.0, part(p.sidebar_muted));
        ui.painter().layout_job(job)
    });
    let below = title.size().y + 2.0;
    let height = words.as_ref().map_or(title.size().y, |w| below + w.size().y) + 14.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::click());
    let fill = style::mix(Color32::TRANSPARENT, p.sidebar_hover, style::hover_t(ui, &resp));
    ui.painter().rect_filled(rect, 8.0, fill);
    let pos = rect.min + egui::vec2(10.0, 7.0);
    ui.painter().galley(pos, title, p.sidebar_fg);
    if let Some(words) = words {
        ui.painter().galley(pos + egui::vec2(0.0, below), words, p.sidebar_muted);
    }
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composed(text: &str, files: &[&str]) -> Composed {
        Composed { text: text.into(), files: files.iter().map(|f| f.to_string()).collect() }
    }

    /// The chat is left, or something is spoken, while an older message is being
    /// changed: what was typed stays, and what had stood there comes back.
    #[test]
    fn an_edit_that_is_not_sent_loses_no_words() {
        let edit = |before: Composed| Editing { key: "websocket:a".into(), at_ms: 5, text: "dịch câu này".into(), files: vec!["C:\\a.png".into()], before };
        let draft = composed("mai nhắc mình", &["C:\\b.pdf"]);
        // Nobody touched it: it is still in the chat.
        assert_eq!(edit(draft.clone()).unsent(composed("dịch câu này ", &["C:\\a.png"])), draft);
        assert_eq!(edit(draft.clone()).unsent(composed("", &[])), draft);
        // Changed words, or another file.
        assert_eq!(edit(draft.clone()).unsent(composed("dịch cả đoạn", &["C:\\a.png"])), composed("dịch cả đoạn\nmai nhắc mình", &["C:\\a.png", "C:\\b.pdf"]));
        assert_eq!(edit(Composed::default()).unsent(composed("dịch câu này", &["C:\\a.png", "C:\\c.png"])), composed("dịch câu này", &["C:\\a.png", "C:\\c.png"]));
        // The same file is not attached twice.
        assert_eq!(composed("a", &["C:\\b.pdf"]).and(draft), composed("a\nmai nhắc mình", &["C:\\b.pdf"]));
    }

    /// The Stop button, Esc and "Thinking" go by this in every chat, also in one
    /// that no list of chats has.
    #[test]
    fn a_chat_at_work_stays_so_until_its_turn_ends() {
        let ids = |ids: &[&str]| ids.iter().map(|i| i.to_string()).collect::<HashSet<String>>();
        let mut running = Running::default();
        running.begins("temporary");
        let began = running.0["temporary"].started;
        // The list of chats is read again in the same frame.
        running.are(&ids(&["temporary", "another"]));
        assert!(running.contains("temporary") && running.contains("another"));
        assert_eq!(running.0["temporary"].started, began, "its clock goes on");
        running.ends("temporary");
        running.are(&ids(&["another"]));
        assert!(!running.contains("temporary") && running.contains("another"));
        running.are(&ids(&[]));
        assert!(running.0.is_empty());
        // Two channels may have a chat 77 each.
        running.begins("telegram:77");
        assert!(running.contains("telegram:77") && !running.contains("discord:77"));
        running.ends("telegram:77");
        assert!(running.0.is_empty());
    }

    /// "Hey PUNI, mấy giờ rồi?" with a draft in the composer: the question goes
    /// out alone, and the draft waits as it was.
    #[test]
    fn a_draft_does_not_go_out_with_spoken_words() {
        let draft = composed("mai nhắc mình", &["C:\\b.pdf"]);
        for others in [Vec::new(), draft.files.clone()] {
            assert_eq!(draft.clone().spoken(" mấy giờ rồi ", &others), (composed("mấy giờ rồi", &[]), draft.clone()));
        }
        assert_eq!(Composed::default().spoken("mấy giờ rồi", &[]), (composed("mấy giờ rồi", &[]), Composed::default()));
        // A picture that was attached to be talked about goes along, but not
        // with a call from somewhere else.
        let picture = composed(" ", &["C:\\a.png"]);
        assert_eq!(picture.clone().spoken("đây là hoa gì", &[]), (composed("đây là hoa gì", &["C:\\a.png"]), composed(" ", &[])));
        assert_eq!(picture.clone().spoken("mấy giờ rồi", &picture.files), (composed("mấy giờ rồi", &[]), picture.clone()));
        // One that was pasted while they talked is what the next words are about.
        let pasted = composed(" ", &["C:\\a.png", "C:\\b.png"]);
        assert_eq!(pasted.spoken("hình này là gì", &picture.files), (composed("hình này là gì", &["C:\\b.png"]), picture));
    }

    /// Settings → "Default working folder": one is chosen, then another, then
    /// none. A chat nothing was said in and the next one go along every time,
    /// and a folder that was picked under the composer stays.
    #[test]
    fn a_chat_without_a_folder_of_its_own_follows_the_one_for_new_chats() {
        let root = std::env::temp_dir().join(format!("puni-given-{}", std::process::id()));
        let [home, first, second, own] = ["home", "dự án", "dự án 2", "riêng"].map(|n| {
            std::fs::create_dir_all(root.join(n)).unwrap();
            root.join(n).to_string_lossy().to_string()
        });
        let mut cfg = punibot_core::config::Config::default();
        cfg.agents.defaults.workspace = home.clone();
        let mut given = GivenFolders::default();
        given.note(&cfg);
        let (mut open, picked) = (WorkspaceScope::from_default(&cfg), WorkspaceScope::new(&own, true));
        for (chosen, works_in) in [(&first, &first), (&second, &second), (&String::new(), &home), (&second, &second)] {
            cfg.agents.defaults.project_folder = chosen.clone();
            given.note(&cfg);
            open = open.for_next_chat(&cfg, &given.0);
            assert_eq!(&open.project_path, works_in);
            assert_eq!(picked.for_next_chat(&cfg, &given.0), picked);
        }
        // Also one that new chats had before.
        let picked = WorkspaceScope::new(&first, true);
        assert_eq!(picked.for_next_chat(&cfg, &given.0).project_path, second);
        given.picked(&first);
        assert_eq!(picked.for_next_chat(&cfg, &given.0), picked);
        // PUNI's own folder is another one now (config.json edited, `/restart`).
        let before = WorkspaceScope::of_home(&cfg);
        cfg.agents.defaults.workspace = root.join("nhà mới").to_string_lossy().to_string();
        cfg.agents.defaults.project_folder.clear();
        given.note(&cfg);
        assert_eq!(before.for_next_chat(&cfg, &given.0), WorkspaceScope::of_home(&cfg));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_files_that_are_there_are_attached_again() {
        let dir = std::env::temp_dir().join(format!("puni-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ảnh.png");
        std::fs::write(&file, "x").unwrap();
        let (file, moved) = (file.to_string_lossy().to_string(), dir.join("đã xoá.pdf").to_string_lossy().to_string());
        // (Of a message of an old version only the name is known.)
        let (there, gone) = still_there(vec![file.clone(), moved, "a.png".into()], std::time::Duration::from_secs(30));
        assert_eq!((there, gone), (vec![file], vec!["đã xoá.pdf".to_string(), "a.png".to_string()]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_words_for_the_voice_are_taken_out_of_an_answer() {
        assert_eq!(shown_words("[laughs] Hôm nay… [whispers] nhỏ thôi nhé"), "Hôm nay… nhỏ thôi nhé");
        assert_eq!(shown_words("Dear [name], [laughs] f trên [a, b]"), "Dear [name], f trên [a, b]");
        assert_eq!(shown_words("copy nguồn đích [options]"), "copy nguồn đích [options]");
    }

    #[test]
    fn a_command_of_his_own_is_no_step_of_an_answer() {
        let step = |id: &str| ToolEventInfo { id: id.into(), name: "exec".into(), status: "running".into(), ..Default::default() };
        // (Steps of earlier versions have no id.)
        assert!(of_an_answer(&[step("call_1")]) && of_an_answer(&[step("")]));
        assert!(!of_an_answer(&[step(&format!("{}exec-1a2b3c4d", commands::OWN_STEP))]) && !of_an_answer(&[]));
    }

    /// What one frame with the card of `path` says.
    fn card_says(ctx: &egui::Context, path: &str) -> Vec<String> {
        fn words(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Vec(all) => all.iter().for_each(|s| words(s, out)),
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                _ => {}
            }
        }
        let answer = format!("Tệp đây.\n[Attached file: {path}]");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 400.0));
        let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        let mut drawn = ctx.run_ui(input, |ui| {
            for f in &crate::thread::split_attachments(&answer).1 {
                attachment_card(ui, f, &Tr::EN);
            }
        });
        drawn.textures_delta.clear();
        let mut said = Vec::new();
        drawn.shapes.iter().for_each(|s| words(&s.shape, &mut said));
        said
    }

    /// The window never waits for a disk: a card is drawn first, and what has
    /// become of its file is known a moment later.
    #[test]
    fn a_card_does_not_wait_for_its_file() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        let dir = std::env::temp_dir().join(format!("puni-card-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kept, gone) = (dir.join("còn.txt"), dir.join("mất.txt"));
        std::fs::write(&kept, "x").unwrap();
        let (kept, gone) = (kept.to_string_lossy().to_string(), gone.to_string_lossy().to_string());
        let says_gone = |path: &str| card_says(&ctx, path).iter().any(|w| w == Tr::EN.file_gone);
        assert!(!says_gone(&gone) && !says_gone(&kept), "nobody has looked yet");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !says_gone(&gone) {
            assert!(std::time::Instant::now() < end, "nobody has looked");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // (Both are on one drive: that one was looked for first or right after.)
        assert!(platform::FILES.was_asked(&kept) && !says_gone(&kept));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `[Attached file: \\server\…]` may stand in any answer. Nobody goes there
    /// before a click, and the card says where that would lead.
    #[test]
    fn a_card_signs_in_nowhere() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        for far in [r"\\puni-no-such-server\x\a.pdf", "//puni-no-such-server/x/a.mp3", r"\\?\UNC\puni-no-such-server\x\a.pdf", r"\\.\UNC\puni-no-such-server\x\a.pdf"] {
            for _ in 0..3 {
                let said = card_says(&ctx, far);
                assert!(said.iter().any(|w| w == "On puni-no-such-server:") && !said.iter().any(|w| w == Tr::EN.file_gone), "{far}: {said:?}");
            }
            assert!(!platform::FILES.was_asked(far), "{far}");
        }
        let device = r"\\?\GLOBALROOT\Device\Mup\puni-no-such-server\x\a.pdf";
        assert!(card_says(&ctx, device).iter().any(|w| w == Tr::EN.file_gone) && !platform::FILES.was_asked(device));
    }

    /// Neither does a picture in the text: this build loads none of them. (Whoever
    /// gives egui_extras a loader has to hold back `file://server/…` first.)
    #[test]
    fn a_picture_in_an_answer_is_fetched_from_nowhere() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        let mut cache = CommonMarkCache::default();
        let pictures = ["file://puni-no-such-server/x/a.png", "https://puni-no-such-server.invalid/a.png"];
        let text = pictures.map(|uri| format!("![a]({uri})")).join("\n\n");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 400.0));
        let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        let mut drawn = ctx.run_ui(input, |ui| {
            CommonMarkViewer::new().show(ui, &mut cache, &text);
        });
        drawn.textures_delta.clear();
        for uri in pictures {
            assert!(ctx.try_load_bytes(uri).is_err(), "{uri}");
        }
    }

    /// Not the model of the chat that was open before it, and not the one that
    /// was the main model when it was opened.
    #[test]
    fn a_new_chat_gets_the_main_model() {
        let mut cfg = punibot_core::config::Config::default();
        assert_eq!(preset_of(&cfg, None, true), None);
        for name in ["nhanh", "mạnh"] {
            cfg.agents.defaults.model_presets.insert(name.into(), Default::default());
        }
        cfg.agents.defaults.model_preset = Some("nhanh".into());
        let of = |cfg: &punibot_core::config::Config, own: &str, empty: bool| preset_of(cfg, Some(own.to_string()), empty).unwrap_or_default();
        assert_eq!((of(&cfg, "mạnh", true), of(&cfg, "mạnh", false)), ("nhanh".into(), "mạnh".into()));
        // `/model mạnh`, or another main model saved in Settings.
        cfg.agents.defaults.model_preset = Some("mạnh".into());
        assert_eq!((of(&cfg, "nhanh", true), of(&cfg, "nhanh", false)), ("mạnh".into(), "nhanh".into()));
        // Picked under the composer: the event the core sends of it changes nothing.
        assert!(punibot_core::config::set_main_model(&mut cfg, "nhanh"));
        assert_eq!((of(&cfg, "nhanh", true), of(&cfg, "nhanh", false)), ("nhanh".into(), "nhanh".into()));
        // The chat's model was removed there.
        cfg.agents.defaults.model_presets.remove("nhanh");
        assert_eq!(of(&cfg, "nhanh", false), "");
    }

    /// A model was picked in an empty chat, and then another main model in Settings:
    /// the context window shows the one the first message goes to.
    #[tokio::test]
    async fn an_empty_chat_goes_by_the_main_model_of_now() {
        use punibot_core::chat_model;
        let root = std::env::temp_dir().join(format!("puni-main-model-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = punibot_core::config::Config::default();
        for name in ["nhanh", "mạnh"] {
            cfg.agents.defaults.model_presets.insert(name.into(), punibot_core::config::ModelPresetConfig { model: format!("model-{name}"), ..Default::default() });
        }
        let state = AppState::new(cfg, punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let key = local_session_key("chua-noi-gi");
        let shown = async || punibot_core::context_report::context_report(&state, &key).await.model;
        chat_model::set(&state, &key, Some("nhanh"));
        assert_eq!(shown().await, "model-nhanh");
        let mut bus = state.subscribe();
        follow_main_model(&state, &key, Some("mạnh"));
        assert_eq!(shown().await, "model-mạnh");
        // The event that comes back of it changes nothing any more.
        assert!(bus.try_recv().is_ok());
        follow_main_model(&state, &key, Some("mạnh"));
        assert!(bus.try_recv().is_err());
        // One without a model of its own goes by the main one anyway.
        let other = local_session_key("chat-khac");
        follow_main_model(&state, &other, Some("mạnh"));
        assert!(chat_model::of_chat(&state, &other).is_none() && bus.try_recv().is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_command_that_only_answers_replaces_no_message() {
        for text in ["dịch câu này", "", "/init", "/review lỗi bảo mật", "/goal viết báo cáo", "/plan đổi màu nút", "/lệnh-riêng x", "/crew run dọn dẹp", "/theme", "/theme xanh dương nhạt", "/theme tối màu xanh ngọc", "/status của tôi", "/help mình với"] {
            assert!(becomes_a_message(text), "{text}");
        }
        for text in ["/status", "/new", "/goal", "/plan off", "/plan", "/model nhanh", "/crew status", "!dir", "/theme dark", "/theme Mặc định", "/theme dùng tokyo-night", "/theme tokyo-night", "/dream-log"] {
            assert!(!becomes_a_message(text), "{text}");
        }
    }

    /// Up in an empty composer: the last message with its files, behind those
    /// that are attached already.
    #[test]
    fn the_last_message_comes_back_with_its_files() {
        let said = |text: &str, files: &[&str]| Item::User { text: text.into(), attachments: files.iter().map(|f| f.to_string()).collect(), created_at_ms: 1 };
        let answer = Item::Assistant { stream_id: String::new(), text: "Đây ạ.".into(), streaming: false };
        let items = [said("chào", &["C:\\x.png"]), said("xem giúp mình", &["C:\\a.png", "C:\\b.pdf"]), answer];
        let last = Composed::last_sent(&items).unwrap();
        assert_eq!(composed("", &["C:\\b.pdf"]).and(last), composed("xem giúp mình", &["C:\\b.pdf", "C:\\a.png"]));
        assert_eq!(Composed::last_sent(&[said("", &["C:\\a.png"])]), Some(composed("", &["C:\\a.png"])));
        assert_eq!(Composed::last_sent(&items[2..]), None);
    }

    #[test]
    fn an_old_pairing_request_does_not_pop_up() {
        let made = |at: f64| serde_json::json!({ "code": "AB12-CD34", "channel": "email", "sender_id": "lan@example.com", "created_at": at });
        assert!(pops_up(&made(1_000_000.0), 1_000_000.0) && pops_up(&made(1_000_000.0), 1_080_000.0));
        assert!(!pops_up(&made(1_000_000.0), 1_086_400.0) && !pops_up(&serde_json::json!({ "code": "x" }), 0.0));
        // Approved too late: both languages say whose code it was.
        for lang in [crate::i18n::Lang::Vi, crate::i18n::Lang::En] {
            let said = crate::channels_page::expired_text(tr(&lang), &made(0.0));
            assert!(said.contains("AB12-CD34") && said.contains("lan@example.com") && said.contains("email") && !said.contains('{'), "{said}");
        }
    }

    /// A chat that is found by its title only can be seen and opened too.
    #[test]
    fn a_found_chat_is_a_row_with_or_without_a_passage() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        let passage = Passage { index: 3, role: "user".into(), at_ms: 1, text: "Soạn hợp đồng thuê nhà ở Đà Nẵng".into(), marks: vec![7..20] };
        let by_title = Hit { key: "websocket:a".into(), title: "Hợp đồng thuê nhà".into(), in_title: true, ..Default::default() };
        let by_text = Hit { key: "websocket:b".into(), passages: vec![passage], ..Default::default() };
        let mut heights = Vec::new();
        for hit in [by_title, by_text] {
            let mut opened = 0;
            let at = egui::pos2(40.0, 20.0);
            let press = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            for events in [vec![egui::Event::PointerMoved(at)], vec![press(true)], vec![press(false)], vec![]] {
                let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(280.0, 400.0))), events, ..Default::default() };
                let mut height = 0.0;
                let mut drawn = ctx.run_ui(input, |ui| {
                    let top = ui.cursor().top();
                    opened += hit_row(ui, &hit, "Chat mới") as i32;
                    height = ui.min_rect().bottom() - top;
                });
                drawn.textures_delta.clear();
                heights.push(height);
            }
            assert_eq!(opened, 1, "{}", hit.key);
        }
        assert!(heights[0] > 25.0 && heights[4] > heights[0] + 10.0, "{heights:?}");
    }
}
