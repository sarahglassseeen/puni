//! Desktop-only preferences, kept apart from the agent's `config.json`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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
    pub sidebar_collapsed: bool,
    /// Windows notification when a turn finishes or a channel message arrives
    /// while the window is hidden or in the background.
    pub notify_on_done: bool,
    /// Picture shown faintly behind the chat (PNG or JPEG), and how visible it is.
    pub background_image: Option<String>,
    pub background_opacity: f32,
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
            sidebar_collapsed: false,
            notify_on_done: true,
            background_image: None,
            background_opacity: 0.15,
            mascot_enabled: true,
            mascot_scale: 1.0,
            mascot_desktop_mode: true,
            mascot_click_through: false,
            mascot_desktop_pos: None,
            mascot_v2_migrated: false,
            mascot_outfit: punibot_mascot::Outfit::default().id().into(),
            mascot_pet_error: None,
        }
    }
}

fn path() -> PathBuf {
    punibot_core::config::data_dir().join("desktop.json")
}

impl Prefs {
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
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

    #[test]
    fn the_desktop_pets_failure_is_kept() {
        let mut p = Prefs::default();
        p.mascot_pet_error = Some(PetFailure { kind: "dcomp".into(), detail: "no DirectComposition".into() });
        let back: Prefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.mascot_pet_error, p.mascot_pet_error);
    }
}
