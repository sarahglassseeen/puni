//! The app's icons: Phosphor (regular weight, MIT, phosphoricons.com), the
//! icon font `assets/fonts/Phosphor.ttf` compiled into the exe (~490 KB) and
//! registered as the font family `icons` (`fonts.rs`). An `Icon` is one
//! glyph of it; `paint` draws it centred in a rect in any colour, so icons
//! stay sharp at every zoom. The file is generated from the codepoints of
//! the `egui-phosphor` crate; the comment after each constant is the
//! Phosphor name.

use eframe::egui::{self, vec2, Align2, Color32, FontFamily, FontId, Rect};

/// The font family holding the icon font.
pub fn family() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// Phosphor draws on a box with a 12.5 % margin; a little over 1 em keeps
/// a 16 px icon as present as 14.5 px text beside it.
const SCALE: f32 = 1.12;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Icon(pub &'static str);

#[allow(dead_code)]
impl Icon {
    pub const PLUS: Icon = Icon("\u{E3D4}"); // plus
    pub const SQUARE_PEN: Icon = Icon("\u{E34C}"); // note-pencil
    pub const NEW_CHAT: Icon = Icon("\u{E16C}"); // chat-circle-dots
    pub const SEARCH: Icon = Icon("\u{E30C}"); // magnifying-glass
    pub const ZAP: Icon = Icon("\u{E2DE}"); // lightning
    pub const BLOCKS: Icon = Icon("\u{E596}"); // puzzle-piece
    pub const APPS: Icon = Icon("\u{E464}"); // squares-four
    pub const CHART: Icon = Icon("\u{E150}"); // chart-bar
    pub const ARCHIVE: Icon = Icon("\u{E00C}"); // archive
    pub const ARCHIVE_RESTORE: Icon = Icon("\u{EE54}"); // box-arrow-up
    pub const TIMER: Icon = Icon("\u{E492}"); // timer
    pub const SETTINGS: Icon = Icon("\u{E272}"); // gear-six
    pub const SLIDERS: Icon = Icon("\u{E434}"); // sliders-horizontal
    pub const APPEARANCE: Icon = Icon("\u{E6C8}"); // palette
    pub const CPU: Icon = Icon("\u{E610}"); // cpu
    pub const PAPERCLIP: Icon = Icon("\u{E39A}"); // paperclip
    pub const MIC: Icon = Icon("\u{E326}"); // microphone
    pub const ARROW_UP: Icon = Icon("\u{E08E}"); // arrow-up
    pub const ARROW_DOWN: Icon = Icon("\u{E03E}"); // arrow-down
    pub const STOP: Icon = Icon("\u{E46C}"); // stop
    pub const LOCK: Icon = Icon("\u{E308}"); // lock-simple
    pub const LOCK_OPEN: Icon = Icon("\u{E30A}"); // lock-simple-open
    pub const CHEVRON_RIGHT: Icon = Icon("\u{E13A}"); // caret-right
    pub const CHEVRON_DOWN: Icon = Icon("\u{E136}"); // caret-down
    pub const CHEVRON_LEFT: Icon = Icon("\u{E138}"); // caret-left
    pub const MOON: Icon = Icon("\u{E330}"); // moon
    pub const SUN: Icon = Icon("\u{E472}"); // sun
    pub const FOLDER: Icon = Icon("\u{E25A}"); // folder-simple
    pub const FOLDER_OPEN: Icon = Icon("\u{E256}"); // folder-open
    pub const FILE_TEXT: Icon = Icon("\u{E23A}"); // file-text
    pub const FILE: Icon = Icon("\u{E230}"); // file
    pub const PENCIL: Icon = Icon("\u{E3B4}"); // pencil-simple
    pub const TERMINAL: Icon = Icon("\u{EAE8}"); // terminal-window
    pub const GLOBE: Icon = Icon("\u{E288}"); // globe
    pub const WEB_SEARCH: Icon = Icon("\u{E28C}"); // globe-hemisphere-west
    pub const PIN: Icon = Icon("\u{E3E2}"); // push-pin
    pub const COPY: Icon = Icon("\u{E1CA}"); // copy
    pub const FORK: Icon = Icon("\u{E27E}"); // git-fork
    pub const PANEL_LEFT: Icon = Icon("\u{EC24}"); // sidebar-simple
    pub const CHECK: Icon = Icon("\u{E182}"); // check
    pub const X: Icon = Icon("\u{E4F6}"); // x
    pub const MESSAGE: Icon = Icon("\u{E168}"); // chat-circle
    pub const PLUG: Icon = Icon("\u{E946}"); // plug
    pub const KEY: Icon = Icon("\u{E2D6}"); // key
    pub const PACKAGE: Icon = Icon("\u{E390}"); // package
    pub const ROTATE: Icon = Icon("\u{E038}"); // arrow-counter-clockwise
    pub const REFRESH: Icon = Icon("\u{E094}"); // arrows-clockwise
    pub const PLAY: Icon = Icon("\u{E3D0}"); // play
    pub const ALERT: Icon = Icon("\u{E4E0}"); // warning
    pub const ALERT_CIRCLE: Icon = Icon("\u{E4E2}"); // warning-circle
    pub const INFO: Icon = Icon("\u{E2CE}"); // info
    pub const LIGHTBULB: Icon = Icon("\u{E2DC}"); // lightbulb
    pub const BOT: Icon = Icon("\u{E762}"); // robot
    pub const DELEGATION: Icon = Icon("\u{E67C}"); // tree-structure
    pub const TARGET: Icon = Icon("\u{E47C}"); // target
    pub const LIST: Icon = Icon("\u{E2F2}"); // list-bullets
    pub const CLOCK: Icon = Icon("\u{E19A}"); // clock
    pub const CALENDAR: Icon = Icon("\u{E10A}"); // calendar-blank
    pub const EXTERNAL: Icon = Icon("\u{E5DE}"); // arrow-square-out
    pub const TRASH: Icon = Icon("\u{E4A6}"); // trash
    pub const WRENCH: Icon = Icon("\u{E5D4}"); // wrench
    pub const SPARKLES: Icon = Icon("\u{E6A2}"); // sparkle
    pub const SPARKLE: Icon = Icon("\u{E6A4}"); // star-four
    pub const IMAGE: Icon = Icon("\u{E2CA}"); // image
    pub const MORE: Icon = Icon("\u{E1FE}"); // dots-three
    pub const MEMORY: Icon = Icon("\u{E74E}"); // brain
    pub const DREAM: Icon = Icon("\u{E58E}"); // moon-stars
    pub const HISTORY: Icon = Icon("\u{E1A0}"); // clock-counter-clockwise
    pub const MAIL: Icon = Icon("\u{E218}"); // envelope-simple
    pub const ACTIVITY: Icon = Icon("\u{E000}"); // pulse
    pub const DATABASE: Icon = Icon("\u{E1DE}"); // database
    pub const EYE: Icon = Icon("\u{E220}"); // eye
    pub const EYE_OFF: Icon = Icon("\u{E224}"); // eye-slash
    pub const DOWNLOAD: Icon = Icon("\u{E20C}"); // download-simple
    pub const IMPORT: Icon = Icon("\u{E428}"); // sign-in
    pub const LAPTOP: Icon = Icon("\u{E586}"); // laptop
    pub const STATUS: Icon = Icon("\u{E18A}"); // circle
    pub const CIRCLE_DASHED: Icon = Icon("\u{E602}"); // circle-dashed
    pub const SHIELD_CHECK: Icon = Icon("\u{E40C}"); // shield-check
    pub const PAIRING: Icon = Icon("\u{E2E2}"); // link
    pub const TASK_COMPLETED: Icon = Icon("\u{E184}"); // check-circle
    pub const TASK_CANCELLED: Icon = Icon("\u{E4F8}"); // x-circle
    pub const LOADER: Icon = Icon("\u{EB44}"); // circle-notch
    pub const ARROW_RIGHT: Icon = Icon("\u{E06C}"); // arrow-right
    pub const MINUS: Icon = Icon("\u{E32A}"); // minus
    pub const HELP: Icon = Icon("\u{E3E8}"); // question
    pub const BELL: Icon = Icon("\u{E0CE}"); // bell
    pub const QUOTE: Icon = Icon("\u{E660}"); // quotes
    pub const CORNER_DOWN_RIGHT: Icon = Icon("\u{E01A}"); // arrow-bend-down-right
    pub const CHATS: Icon = Icon("\u{E17E}"); // chats-circle
    pub const HOUSE: Icon = Icon("\u{E2C6}"); // house-simple
    pub const CARET_UP: Icon = Icon("\u{E13C}"); // caret-up
    pub const CIRCLE: Icon = Icon("\u{E18A}"); // circle
    pub const CHECK_CIRCLE: Icon = Icon("\u{E184}"); // check-circle
    pub const CIRCLE_NOTCH: Icon = Icon("\u{EB44}"); // circle-notch
    pub const CODE: Icon = Icon("\u{E1BC}"); // code
    pub const GIT_BRANCH: Icon = Icon("\u{E278}"); // git-branch
    pub const LIST_CHECKS: Icon = Icon("\u{EADC}"); // list-checks
    pub const USER_CIRCLE: Icon = Icon("\u{E4C4}"); // user-circle
    pub const ARROW_SQUARE_IN: Icon = Icon("\u{E5DC}"); // arrow-square-in
    pub const SPEAKER_HIGH: Icon = Icon("\u{E44A}"); // speaker-high
    pub const SPEAKER_SLASH: Icon = Icon("\u{E45A}"); // speaker-slash
    pub const WAVEFORM: Icon = Icon("\u{E802}"); // waveform
    pub const SHIRT: Icon = Icon("\u{E670}"); // t-shirt
    pub const PLAN: Icon = Icon("\u{E31A}"); // map-trifold
    /// Every icon, for tests.
    pub const ALL: &[Icon] = &[Icon::PLUS, Icon::SQUARE_PEN, Icon::NEW_CHAT, Icon::SEARCH, Icon::ZAP, Icon::BLOCKS, Icon::APPS, Icon::CHART, Icon::ARCHIVE, Icon::ARCHIVE_RESTORE, Icon::TIMER, Icon::SETTINGS, Icon::SLIDERS, Icon::APPEARANCE, Icon::CPU, Icon::PAPERCLIP, Icon::MIC, Icon::ARROW_UP, Icon::ARROW_DOWN, Icon::STOP, Icon::LOCK, Icon::LOCK_OPEN, Icon::CHEVRON_RIGHT, Icon::CHEVRON_DOWN, Icon::CHEVRON_LEFT, Icon::MOON, Icon::SUN, Icon::FOLDER, Icon::FOLDER_OPEN, Icon::FILE_TEXT, Icon::FILE, Icon::PENCIL, Icon::TERMINAL, Icon::GLOBE, Icon::WEB_SEARCH, Icon::PIN, Icon::COPY, Icon::FORK, Icon::PANEL_LEFT, Icon::CHECK, Icon::X, Icon::MESSAGE, Icon::PLUG, Icon::KEY, Icon::PACKAGE, Icon::ROTATE, Icon::REFRESH, Icon::PLAY, Icon::ALERT, Icon::ALERT_CIRCLE, Icon::INFO, Icon::LIGHTBULB, Icon::BOT, Icon::DELEGATION, Icon::TARGET, Icon::LIST, Icon::CLOCK, Icon::CALENDAR, Icon::EXTERNAL, Icon::TRASH, Icon::WRENCH, Icon::SPARKLES, Icon::SPARKLE, Icon::IMAGE, Icon::MORE, Icon::MEMORY, Icon::DREAM, Icon::HISTORY, Icon::MAIL, Icon::ACTIVITY, Icon::DATABASE, Icon::EYE, Icon::EYE_OFF, Icon::DOWNLOAD, Icon::IMPORT, Icon::LAPTOP, Icon::STATUS, Icon::CIRCLE_DASHED, Icon::SHIELD_CHECK, Icon::PAIRING, Icon::TASK_COMPLETED, Icon::TASK_CANCELLED, Icon::LOADER, Icon::ARROW_RIGHT, Icon::MINUS, Icon::HELP, Icon::BELL, Icon::QUOTE, Icon::CORNER_DOWN_RIGHT, Icon::CHATS, Icon::HOUSE, Icon::CARET_UP, Icon::PLAN];
}

/// The icon for a tool step, by tool name.
pub fn for_tool(name: &str) -> Icon {
    let n = name.to_ascii_lowercase();
    let has = |s: &str| n.contains(s);
    if n.starts_with("mcp_") || has("call_tool") || has("tool_search") {
        Icon::PLUG
    } else if n == "git" {
        Icon::GIT_BRANCH
    } else if n == "verify" {
        Icon::SHIELD_CHECK
    } else if n == "todo_write" {
        Icon::LIST_CHECKS
    } else if n == "ask_user" {
        Icon::HELP
    } else if n == "present_plan" {
        Icon::PLAN
    } else if n == "coding_agent" {
        Icon::CODE
    } else if has("exec") || has("shell") || has("process") || has("powershell") {
        Icon::TERMINAL
    } else if has("web_search") || has("search_web") {
        Icon::WEB_SEARCH
    } else if has("web") || has("fetch") || has("browse") {
        Icon::GLOBE
    } else if has("write") || has("edit") || has("patch") {
        Icon::PENCIL
    } else if has("read") || has("doc") || has("pdf") {
        Icon::FILE_TEXT
    } else if has("list") || has("dir") || has("find") || has("glob") {
        Icon::FOLDER
    } else if has("grep") || has("search") {
        Icon::SEARCH
    } else if has("spawn") || has("agent") || has("task") {
        Icon::DELEGATION
    } else if has("message") || has("send") || has("notify") {
        Icon::MESSAGE
    } else if has("cron") || has("schedule") || has("remind") {
        Icon::CLOCK
    } else if has("image") || has("screenshot") {
        Icon::IMAGE
    } else if has("memory") || has("dream") {
        Icon::MEMORY
    } else if has("goal") {
        Icon::TARGET
    } else {
        Icon::WRENCH
    }
}

/// Draw `icon` centred in `rect` (its shorter side is the icon size).
pub fn paint(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let size = rect.width().min(rect.height());
    painter.text(rect.center(), Align2::CENTER_CENTER, icon.0, FontId::new(size * SCALE, family()), color);
}

/// An icon as a widget of `size`×`size`.
pub fn show(ui: &mut egui::Ui, icon: Icon, size: f32, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    paint(ui.painter(), rect, icon, color);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_is_one_private_use_glyph() {
        for icon in Icon::ALL {
            let mut cs = icon.0.chars();
            let c = cs.next().expect("empty icon");
            assert!(cs.next().is_none(), "{:?} is more than one char", icon);
            assert!((0xE000..=0xF8FF).contains(&(c as u32)), "{:?} is not a Phosphor codepoint", icon);
        }
    }

    #[test]
    fn tools_get_icons() {
        assert_eq!(for_tool("exec"), Icon::TERMINAL);
        assert_eq!(for_tool("mcp_github_search"), Icon::PLUG);
        assert_eq!(for_tool("something_else"), Icon::WRENCH);
    }
}
