//! Desktop-only preferences, kept apart from the agent's `config.json`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::i18n::Lang;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub language: Lang,
    pub theme: ThemeChoice,
    /// Set after the first launch has turned "start with Windows" on, so a later
    /// "off" choice is never overridden.
    pub autostart_initialized: bool,
    /// The "still running in the tray" notice has been shown once.
    pub tray_notice_shown: bool,
    pub show_reasoning: bool,
    pub font_scale: f32,
    /// The owner's own text size while a theme shows another one.
    pub own_font_scale: Option<f32>,
    pub sidebar_collapsed: bool,
    /// Windows notification when a turn finishes or a channel message arrives
    /// while the window is hidden or in the background.
    pub notify_on_done: bool,
    /// Picture shown faintly behind the chat (PNG or JPEG), and how visible it is.
    pub background_image: Option<String>,
    pub background_opacity: f32,
    /// The picture (its path) that could not be shown: Settings says so, and it is
    /// tried again now and then (`platform::PictureReader`).
    #[serde(skip)]
    pub background_failed: Option<String>,
    /// Interactive 2D fox-girl mascot (desktop pet or bottom-right overlay).
    pub mascot_enabled: bool,
    pub mascot_scale: f32,
    pub mascot_desktop_mode: bool,
    pub mascot_click_through: bool,
    pub mascot_desktop_pos: Option<[f32; 2]>,
    pub mascot_v2_migrated: bool,
    /// What the mascot wears (`punibot_mascot::Outfit::id`).
    pub mascot_outfit: String,
    /// Why the desktop pet went back into the app (shown in Settings and the
    /// mascot's menu until it is tried again or makes it onto the desktop).
    pub mascot_pet_error: Option<PetFailure>,
    /// Where the window stood when it was last hidden or PUNI ended.
    pub window: Option<WindowPlace>,
}

/// The outer edges of the window, in pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowPlace {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// The rest is then where it stands once it is not.
    pub maximized: bool,
}

/// Why the desktop pet could not stay on the desktop.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PetFailure {
    /// gpu (no adapter or device), dcomp (no transparent layer), driver (the
    /// graphics driver crashed), crash, spawn (the process did not start) or start.
    pub kind: String,
    /// The technical reason: what the pet said and how it ended.
    pub detail: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            language: Lang::Vi,
            theme: ThemeChoice::System,
            autostart_initialized: false,
            tray_notice_shown: false,
            show_reasoning: true,
            font_scale: 1.0,
            own_font_scale: None,
            sidebar_collapsed: false,
            notify_on_done: true,
            background_image: None,
            background_opacity: 0.15,
            background_failed: None,
            mascot_enabled: true,
            mascot_scale: 1.0,
            mascot_desktop_mode: true,
            mascot_click_through: false,
            mascot_desktop_pos: None,
            mascot_v2_migrated: false,
            mascot_outfit: punibot_mascot::Outfit::default().id().into(),
            mascot_pet_error: None,
            window: None,
        }
    }
}

fn path() -> PathBuf {
    punibot_core::config::data_dir().join("desktop.json")
}

impl Prefs {
    pub fn load() -> Self {
        let mut prefs = Self::read(&path());
        punibot_core::theme::settle_picture(prefs.background_image.as_deref());
        if !prefs.settle_text_size(punibot_core::theme::resolved_active().font_scale) {
            punibot_core::theme::text_size_is_the_owners();
        }
        prefs
    }

    /// What can be understood of the file. A value of the wrong kind (written by
    /// hand, or by another version) costs only itself, as in `config.json`.
    fn read(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else { return Self::default() };
        let text = String::from_utf8_lossy(&bytes);
        let Ok(Value::Object(mut all)) = serde_json::from_str(text.trim_start_matches('\u{feff}')) else {
            // Kept: the next save writes over it, often at once.
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let _ = std::fs::copy(path, path.with_file_name(format!("desktop.broken-{stamp}.json")));
            return Self::default();
        };
        // (Each is good or bad by itself: none depends on another one.)
        all.retain(|key, value| serde_json::from_value::<Self>(json!({ key: value.clone() })).is_ok());
        serde_json::from_value(Value::Object(all)).unwrap_or_default()
    }

    /// The text size the theme in use brings, or `None`: it has none, or was reset.
    /// The owner's own is kept beside it and comes back then.
    pub fn theme_text_size(&mut self, theirs: Option<f32>) {
        match theirs {
            Some(size) => {
                self.own_font_scale.get_or_insert(self.font_scale);
                self.font_scale = size.clamp(0.8, 1.6);
            }
            None => self.font_scale = self.own_font_scale.take().unwrap_or(self.font_scale),
        }
    }

    /// The same when PUNI starts. Until 0.7.2 the owner's own size was not kept: a
    /// theme's that is shown gives way to the usual one. `false`: another one is
    /// shown than the theme's, so he has set it himself since.
    fn settle_text_size(&mut self, theirs: Option<f32>) -> bool {
        match (theirs, self.own_font_scale) {
            (Some(size), None) if (size - self.font_scale).abs() > 0.01 => return false,
            (Some(_), None) => self.own_font_scale = Some(1.0),
            (Some(_), Some(_)) => {}
            (None, _) => self.theme_text_size(None),
        }
        true
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(tmp, p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_prefs_trigger_mascot_v2_migration() {
        let p: Prefs = serde_json::from_str(r#"{"mascot_enabled": false, "mascot_scale": 1.0}"#).unwrap();
        assert!(!p.mascot_enabled);
        assert!(!p.mascot_v2_migrated);
        assert!(p.mascot_desktop_mode);
        assert_eq!(p.mascot_pet_error, None);
    }

    /// One value of the wrong kind cost the owner all of them.
    #[test]
    fn a_wrong_value_costs_only_itself() {
        let dir = std::env::temp_dir().join(format!("pb-prefs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("desktop.json");
        let read = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            Prefs::read(&file)
        };
        let copies = || std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| *p != file).collect::<Vec<_>>();
        let place = WindowPlace { x: 10, y: 20, w: 900, h: 700, maximized: true };
        let whole = Prefs { language: Lang::En, theme: ThemeChoice::Dark, autostart_initialized: true, font_scale: 1.2, window: Some(place), ..Default::default() };
        let text = serde_json::to_string_pretty(&whole).unwrap();
        // As it was saved, from Notepad too, and with what another version knows.
        for good in [text.clone(), format!("\u{feff}{text}"), text.replacen('{', r#"{ "later": [1],"#, 1)] {
            assert_eq!(json!(read(good.as_bytes())), json!(whole), "{good}");
        }
        for (key, wrong, usual) in [
            ("theme", json!("blue"), json!("system")),
            // (What a size that is no number is saved as.)
            ("font_scale", Value::Null, json!(1.0)),
            ("notify_on_done", json!("no"), json!(true)),
            ("window", json!({ "x": "left" }), Value::Null),
            ("mascot_desktop_pos", json!([1.0]), Value::Null),
        ] {
            let (mut file, mut want) = (json!(whole), json!(whole));
            (file[key], want[key]) = (wrong, usual);
            assert_eq!(json!(read(file.to_string().as_bytes())), want, "{key}");
        }
        // No settings at all: the usual ones, and what was there is kept.
        assert!(copies().is_empty());
        let cut = &text.as_bytes()[..text.len() / 2];
        assert_eq!(json!(read(cut)), json!(Prefs::default()));
        let kept = copies();
        assert!(kept.len() == 1 && std::fs::read(&kept[0]).unwrap() == cut, "{kept:?}");
        // The first start has no file, and none is made.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(json!(Prefs::read(&file)), json!(Prefs::default()));
        assert!(copies().len() == 1 && !file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_desktop_pets_failure_is_kept() {
        let mut p = Prefs::default();
        p.mascot_pet_error = Some(PetFailure { kind: "dcomp".into(), detail: "no DirectComposition".into() });
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.mascot_pet_error, p.mascot_pet_error);
    }

    #[test]
    fn a_themes_text_size_gives_the_owners_back() {
        let mut p = Prefs { font_scale: 1.1, ..Default::default() };
        p.theme_text_size(None);
        assert_eq!(p.font_scale, 1.1, "no theme has a size: his own stays");
        for theirs in [1.4, 0.9] {
            p.theme_text_size(Some(theirs));
            assert_eq!(p.font_scale, theirs);
        }
        // (Also over a restart.)
        let mut p: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(p.settle_text_size(Some(0.9)) && p.font_scale == 0.9);
        p.theme_text_size(None);
        assert_eq!((p.font_scale, p.own_font_scale), (1.1, None));
        // Moved in Settings while a theme's was shown: that is his own now.
        p.theme_text_size(Some(1.4));
        (p.font_scale, p.own_font_scale) = (1.2, None);
        p.theme_text_size(None);
        assert_eq!(p.font_scale, 1.2);
        // Settings of 0.7.2: the size of a theme, and one he has set since.
        let mut old = Prefs { font_scale: 1.4, ..Default::default() };
        assert!(!old.settle_text_size(Some(1.2)) && old.font_scale == 1.4);
        assert!(old.settle_text_size(Some(1.4)) && old.font_scale == 1.4);
        old.theme_text_size(None);
        assert_eq!(old.font_scale, 1.0);
    }

    /// A picture that could not be shown stays the owner's choice (its drive may be
    /// back at the next start), and is tried again then.
    #[test]
    fn a_picture_that_failed_is_kept_and_tried_again() {
        let p = Prefs { background_image: Some("E:/x.png".into()), background_failed: Some("E:/x.png".into()), ..Default::default() };
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!((back.background_image.as_deref(), back.background_failed), (Some("E:/x.png"), None));
    }
}
