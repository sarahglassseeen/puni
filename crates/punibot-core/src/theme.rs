//! PUNI's Antigravity-style `/theme` backend engine.
//!
//! Pure-core color and theme state with ZERO UI/egui dependencies:
//! - 10 curated built-in presets, each with cohesive light and dark palettes.
//! - Hex (`#rgb`, `#rrggbb`, `#rrggbbaa`) and JSONC (`//` comments, trailing commas) parsing.
//! - Smart palette derivation from core seeds (`background`, `foreground`, `primary`, …).
//! - WCAG 2.1 relative luminance and contrast checker with self-correction warnings.
//! - Persistent storage under `<data_dir>/themes/` (atomic writes, <= 64 KiB, validated slugs & wallpapers).
//! - Instant `/theme` slash handler, `ui_theme` agent tool, and `[Theme]` prompt builder.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use crate::events::BusEvent;
use crate::state::AppState;

/// Maximum serialized size of a custom theme file (64 KiB).
const MAX_THEME_BYTES: usize = 64 * 1024;
/// Default rounded corner radius in pixels.
const DEFAULT_CORNER_RADIUS: u8 = 12;
const MIN_CORNER_RADIUS: u8 = 4;
const MAX_CORNER_RADIUS: u8 = 20;
const MIN_FONT_SCALE: f32 = 0.80;
const MAX_FONT_SCALE: f32 = 1.40;
const MIN_WALLPAPER_OPACITY: f32 = 0.03;
const MAX_WALLPAPER_OPACITY: f32 = 0.60;
const DEFAULT_WALLPAPER_OPACITY: f32 = 0.15;
const ALLOWED_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];

/// Whether the app can show a picture. This crate has no decoders of its own.
static CAN_SHOW: std::sync::OnceLock<fn(&str) -> bool> = std::sync::OnceLock::new();

/// Set by the app when it starts: `ui_theme` says so when a wallpaper cannot be shown.
pub fn pictures_are_tried_by(can_show: fn(&str) -> bool) {
    let _ = CAN_SHOW.set(can_show);
}

/// The half of a theme on the screen: 1 light, 2 dark, 0 as long as the app has not said.
static ON_SCREEN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Told by the app: where Windows decides between light and dark, only it knows which
/// one the owner sees.
pub fn on_screen(dark: bool) {
    ON_SCREEN.store(1 + u8::from(dark), std::sync::atomic::Ordering::Relaxed);
}

/// Complete 25-token RGB/RGBA palette for one polarity (light or dark).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemePalette {
    pub bg: [u8; 3],
    pub fg: [u8; 3],
    pub body: [u8; 3],
    pub muted_fg: [u8; 3],
    pub sidebar: [u8; 3],
    pub sidebar_fg: [u8; 3],
    pub sidebar_muted: [u8; 3],
    pub sidebar_selected: [u8; 3],
    pub sidebar_hover: [u8; 3],
    pub border: [u8; 3],
    pub border_strong: [u8; 3],
    pub secondary: [u8; 3],
    pub card: [u8; 3],
    pub bubble: [u8; 3],
    pub primary: [u8; 3],
    pub primary_fg: [u8; 3],
    pub accent: [u8; 3],
    pub accent_soft: [u8; 3],
    pub rail: [u8; 3],
    pub link: [u8; 3],
    pub ok: [u8; 3],
    pub warn: [u8; 3],
    pub danger: [u8; 3],
    pub danger_bg: [u8; 3],
    pub shadow: [u8; 4],
}

/// Summary shown in `/theme list`, pickers, and tool listings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThemeSummary {
    pub id: String,
    pub label: String,
    pub description: String,
    /// `"light"` | `"dark"` | `"system"`
    pub mode: String,
    pub builtin: bool,
    pub active: bool,
    /// `[bg, card/sidebar, primary]` preview colors.
    pub swatches: [[u8; 3]; 3],
}

/// Fully resolved active theme handed to front ends.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub id: String,
    pub label: String,
    pub is_default: bool,
    pub light: ThemePalette,
    pub dark: ThemePalette,
    pub mode: Option<String>,
    pub font_scale: Option<f32>,
    /// `4..=20`, default `12`.
    pub corner_radius: u8,
    /// `Some(Some((path, opacity)))` = set, `Some(None)` = clear, `None` = keep
    /// (no theme has brought one, so what is there is the owner's own).
    pub wallpaper: Option<Option<(String, f32)>>,
}

struct BuiltinPreset {
    id: &'static str,
    label: &'static str,
    description_en: &'static str,
    description_vi: &'static str,
    mode: &'static str,
    light: ThemePalette,
    dark: ThemePalette,
}

impl BuiltinPreset {
    fn description(&self) -> &'static str {
        if crate::island::ui_vi() {
            self.description_vi
        } else {
            self.description_en
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WallpaperState {
    path: String,
    opacity: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveState {
    #[serde(default = "default_theme_id")]
    active: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    font_scale: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    corner_radius: Option<u8>,
    /// The picture a theme or `ui_theme` brought in. One the owner chose in
    /// Settings is not known here ([`picture_is_the_owners`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wallpaper: Option<WallpaperState>,
    /// It was taken away since, or `clear_wallpaper` was asked for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wallpaper_cleared: bool,
}

fn default_theme_id() -> String {
    "default".to_string()
}

impl Default for ActiveState {
    fn default() -> Self {
        Self {
            active: default_theme_id(),
            mode: Some("system".to_string()),
            font_scale: None,
            corner_radius: Some(DEFAULT_CORNER_RADIUS),
            wallpaper: None,
            wallpaper_cleared: false,
        }
    }
}

#[derive(Debug, Clone)]
struct CustomTheme {
    id: String,
    label: String,
    description: String,
    mode: String,
    light: ThemePalette,
    dark: ThemePalette,
    font_scale: Option<f32>,
    corner_radius: Option<u8>,
    wallpaper: Option<WallpaperState>,
}

// ------------------------------------------------------------ built-in presets

const BUILTINS: &[BuiltinPreset] = &[
    // 1. Exact original PUNI LIGHT & DARK palettes.
    BuiltinPreset {
        id: "default",
        label: "Mặc định / Default",
        description_en: "Original PUNI warm neutral surfaces with signature orange accent.",
        description_vi: "Giao diện PUNI gốc tông trung tính ấm với điểm nhấn cam đặc trưng.",
        mode: "system",
        light: ThemePalette {
            bg: [0xFF, 0xFF, 0xFF],
            fg: [0x14, 0x14, 0x13],
            body: [0x2B, 0x2B, 0x29],
            muted_fg: [0x73, 0x72, 0x6C],
            sidebar: [0xF7, 0xF7, 0xF5],
            sidebar_fg: [0x3D, 0x3D, 0x3A],
            sidebar_muted: [0x70, 0x6F, 0x69],
            sidebar_selected: [0xE8, 0xE8, 0xE4],
            sidebar_hover: [0xEF, 0xEF, 0xEC],
            border: [0xE6, 0xE6, 0xE2],
            border_strong: [0xD3, 0xD3, 0xCE],
            secondary: [0xF3, 0xF3, 0xF0],
            card: [0xFF, 0xFF, 0xFF],
            bubble: [0xF1, 0xF1, 0xEE],
            primary: [0xF2, 0x59, 0x1A],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0xF2, 0x59, 0x1A],
            accent_soft: [0xFF, 0xF0, 0xE8],
            rail: [0xE6, 0xE6, 0xE2],
            link: [0xC2, 0x41, 0x0C],
            ok: [0x16, 0xA3, 0x6E],
            warn: [0xA1, 0x62, 0x07],
            danger: [0xD4, 0x45, 0x45],
            danger_bg: [0xFD, 0xEE, 0xEE],
            shadow: [0, 0, 0, 16],
        },
        dark: ThemePalette {
            bg: [0x26, 0x26, 0x24],
            fg: [0xFA, 0xF9, 0xF5],
            body: [0xE5, 0xE4, 0xDE],
            muted_fg: [0xA3, 0xA1, 0x98],
            sidebar: [0x1F, 0x1E, 0x1D],
            sidebar_fg: [0xD6, 0xD5, 0xCE],
            sidebar_muted: [0x99, 0x97, 0x90],
            sidebar_selected: [0x35, 0x34, 0x32],
            sidebar_hover: [0x2B, 0x2A, 0x28],
            border: [0x3A, 0x39, 0x37],
            border_strong: [0x4F, 0x4E, 0x4B],
            secondary: [0x38, 0x37, 0x35],
            card: [0x30, 0x30, 0x2E],
            bubble: [0x1A, 0x19, 0x18],
            primary: [0xF2, 0x6B, 0x3A],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0xF2, 0x6B, 0x3A],
            accent_soft: [0x3D, 0x24, 0x18],
            rail: [0x3A, 0x39, 0x37],
            link: [0xF5, 0x9A, 0x70],
            ok: [0x2F, 0xBF, 0x8A],
            warn: [0xE0, 0xA8, 0x4A],
            danger: [0xE0, 0x70, 0x70],
            danger_bg: [0x3A, 0x1F, 0x1D],
            shadow: [0, 0, 0, 110],
        },
    },
    // 2. Catppuccin (Latte Light & Mocha Dark)
    BuiltinPreset {
        id: "catppuccin",
        label: "Catppuccin",
        description_en: "Soothing pastel Latte light and Mocha dark with mauve accent.",
        description_vi: "Bảng màu pastel dịu mắt Latte (sáng) & Mocha (tối) nhấn tím mauve.",
        mode: "system",
        light: ThemePalette {
            bg: [0xEF, 0xF1, 0xF5],
            fg: [0x4C, 0x4F, 0x69],
            body: [0x4C, 0x4F, 0x69],
            muted_fg: [0x6C, 0x6F, 0x85],
            sidebar: [0xE6, 0xE9, 0xEF],
            sidebar_fg: [0x4C, 0x4F, 0x69],
            sidebar_muted: [0x6C, 0x6F, 0x85],
            sidebar_selected: [0xCC, 0xD0, 0xDA],
            sidebar_hover: [0xDC, 0xE0, 0xE8],
            border: [0xCC, 0xD0, 0xDA],
            border_strong: [0xBC, 0xC0, 0xCC],
            secondary: [0xE6, 0xE9, 0xEF],
            card: [0xFF, 0xFF, 0xFF],
            bubble: [0xE6, 0xE9, 0xEF],
            primary: [0x88, 0x39, 0xEF],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0x88, 0x39, 0xEF],
            accent_soft: [0xEC, 0xE2, 0xFC],
            rail: [0xCC, 0xD0, 0xDA],
            link: [0x1E, 0x66, 0xF5],
            ok: [0x40, 0xA0, 0x2B],
            warn: [0xDF, 0x8E, 0x1D],
            danger: [0xD2, 0x0F, 0x39],
            danger_bg: [0xFC, 0xE4, 0xE9],
            shadow: [76, 79, 105, 22],
        },
        dark: ThemePalette {
            bg: [0x1E, 0x1E, 0x2E],
            fg: [0xCD, 0xD6, 0xF4],
            body: [0xBA, 0xC2, 0xDE],
            muted_fg: [0x93, 0x99, 0xB2],
            sidebar: [0x18, 0x18, 0x25],
            sidebar_fg: [0xCD, 0xD6, 0xF4],
            sidebar_muted: [0x93, 0x99, 0xB2],
            sidebar_selected: [0x31, 0x32, 0x44],
            sidebar_hover: [0x25, 0x25, 0x36],
            border: [0x31, 0x32, 0x44],
            border_strong: [0x45, 0x47, 0x5A],
            secondary: [0x31, 0x32, 0x44],
            card: [0x26, 0x26, 0x38],
            bubble: [0x18, 0x18, 0x25],
            primary: [0xCB, 0xA6, 0xF7],
            primary_fg: [0x11, 0x11, 0x1B],
            accent: [0xCB, 0xA6, 0xF7],
            accent_soft: [0x32, 0x2A, 0x45],
            rail: [0x31, 0x32, 0x44],
            link: [0x89, 0xB4, 0xFA],
            ok: [0xA6, 0xE3, 0xA1],
            warn: [0xF9, 0xE2, 0xAF],
            danger: [0xF3, 0x8B, 0xA8],
            danger_bg: [0x3B, 0x22, 0x2C],
            shadow: [17, 17, 27, 130],
        },
    },
    // 3. Tokyo Night (Night Dark & Day Light)
    BuiltinPreset {
        id: "tokyo-night",
        label: "Tokyo Night",
        description_en: "Deep indigo night skies with crisp blue accents, plus Day light.",
        description_vi: "Nền xanh đêm Tokyo tương phản sắc nét với điểm nhấn xanh dương.",
        mode: "dark",
        light: ThemePalette {
            bg: [0xE1, 0xE2, 0xE7],
            fg: [0x37, 0x60, 0xBF],
            body: [0x33, 0x46, 0x7C],
            muted_fg: [0x61, 0x72, 0xB0],
            sidebar: [0xD5, 0xD6, 0xDB],
            sidebar_fg: [0x37, 0x60, 0xBF],
            sidebar_muted: [0x61, 0x72, 0xB0],
            sidebar_selected: [0xC4, 0xC8, 0xDA],
            sidebar_hover: [0xCB, 0xCF, 0xD8],
            border: [0xC4, 0xC8, 0xDA],
            border_strong: [0xA8, 0xAE, 0xCB],
            secondary: [0xD0, 0xD5, 0xE3],
            card: [0xEC, 0xEE, 0xF3],
            bubble: [0xD5, 0xD6, 0xDB],
            primary: [0x2E, 0x7D, 0xE9],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0x2E, 0x7D, 0xE9],
            accent_soft: [0xD7, 0xE5, 0xFA],
            rail: [0xC4, 0xC8, 0xDA],
            link: [0x00, 0x6C, 0x86],
            ok: [0x58, 0x75, 0x39],
            warn: [0x8C, 0x6C, 0x3E],
            danger: [0xF5, 0x2A, 0x65],
            danger_bg: [0xFD, 0xE4, 0xEC],
            shadow: [55, 96, 191, 20],
        },
        dark: ThemePalette {
            bg: [0x1A, 0x1B, 0x26],
            fg: [0xC0, 0xCA, 0xF5],
            body: [0xA9, 0xB1, 0xD6],
            muted_fg: [0x78, 0x7C, 0x99],
            sidebar: [0x16, 0x16, 0x1E],
            sidebar_fg: [0xC0, 0xCA, 0xF5],
            sidebar_muted: [0x78, 0x7C, 0x99],
            sidebar_selected: [0x29, 0x2E, 0x42],
            sidebar_hover: [0x1F, 0x23, 0x35],
            border: [0x29, 0x2E, 0x42],
            border_strong: [0x3B, 0x42, 0x61],
            secondary: [0x24, 0x28, 0x3B],
            card: [0x1F, 0x23, 0x35],
            bubble: [0x16, 0x16, 0x1E],
            primary: [0x7A, 0xA2, 0xF7],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0x7A, 0xA2, 0xF7],
            accent_soft: [0x22, 0x2B, 0x45],
            rail: [0x29, 0x2E, 0x42],
            link: [0x7D, 0xCF, 0xFF],
            ok: [0x9E, 0xCE, 0x6A],
            warn: [0xE0, 0xAF, 0x68],
            danger: [0xF7, 0x76, 0x8E],
            danger_bg: [0x39, 0x20, 0x2B],
            shadow: [10, 11, 16, 140],
        },
    },
    // 4. Dracula (Dark & Alucard Light)
    BuiltinPreset {
        id: "dracula",
        label: "Dracula",
        description_en: "Classic violet-accented dark theme with warm Alucard light mode.",
        description_vi: "Giao diện tối Dracula nhấn tím cổ điển kèm bản sáng Alucard.",
        mode: "dark",
        light: ThemePalette {
            bg: [0xFF, 0xFB, 0xEB],
            fg: [0x1F, 0x1F, 0x1F],
            body: [0x2E, 0x2E, 0x2B],
            muted_fg: [0x6C, 0x66, 0x4B],
            sidebar: [0xF5, 0xF1, 0xDF],
            sidebar_fg: [0x1F, 0x1F, 0x1F],
            sidebar_muted: [0x6C, 0x66, 0x4B],
            sidebar_selected: [0xE4, 0xDE, 0xC6],
            sidebar_hover: [0xEC, 0xE7, 0xD3],
            border: [0xDF, 0xDA, 0xC5],
            border_strong: [0xC7, 0xC0, 0xA8],
            secondary: [0xEF, 0xEB, 0xD9],
            card: [0xFF, 0xFF, 0xFF],
            bubble: [0xF2, 0xEE, 0xDC],
            primary: [0x64, 0x4A, 0xC9],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0x64, 0x4A, 0xC9],
            accent_soft: [0xEC, 0xE7, 0xFA],
            rail: [0xDF, 0xDA, 0xC5],
            link: [0x64, 0x4A, 0xC9],
            ok: [0x14, 0x71, 0x0A],
            warn: [0x84, 0x6E, 0x15],
            danger: [0xCB, 0x3A, 0x2A],
            danger_bg: [0xFD, 0xE8, 0xE6],
            shadow: [31, 31, 31, 18],
        },
        dark: ThemePalette {
            bg: [0x28, 0x2A, 0x36],
            fg: [0xF8, 0xF8, 0xF2],
            body: [0xE2, 0xE2, 0xDC],
            muted_fg: [0x98, 0xA0, 0xBF],
            sidebar: [0x21, 0x22, 0x2C],
            sidebar_fg: [0xF8, 0xF8, 0xF2],
            sidebar_muted: [0x98, 0xA0, 0xBF],
            sidebar_selected: [0x44, 0x47, 0x5A],
            sidebar_hover: [0x34, 0x37, 0x46],
            border: [0x3C, 0x3F, 0x52],
            border_strong: [0x4F, 0x53, 0x6C],
            secondary: [0x38, 0x3A, 0x4A],
            card: [0x2F, 0x31, 0x3E],
            bubble: [0x21, 0x22, 0x2C],
            primary: [0xBD, 0x93, 0xF9],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0xBD, 0x93, 0xF9],
            accent_soft: [0x3A, 0x30, 0x4E],
            rail: [0x3C, 0x3F, 0x52],
            link: [0x8B, 0xE9, 0xFD],
            ok: [0x50, 0xFA, 0x7B],
            warn: [0xF1, 0xFA, 0x8C],
            danger: [0xFF, 0x55, 0x55],
            danger_bg: [0x40, 0x24, 0x2A],
            shadow: [15, 16, 22, 135],
        },
    },
    // 5. Nord (Polar Night & Snow Storm)
    BuiltinPreset {
        id: "nord",
        label: "Nord",
        description_en: "Arctic blue-gray Polar Night dark and Snow Storm light.",
        description_vi: "Sắc xám xanh Bắc Cực dịu mắt: Polar Night (tối) & Snow Storm (sáng).",
        mode: "dark",
        light: ThemePalette {
            bg: [0xEC, 0xEF, 0xF4],
            fg: [0x2E, 0x34, 0x40],
            body: [0x3B, 0x42, 0x52],
            muted_fg: [0x5E, 0x67, 0x79],
            sidebar: [0xE5, 0xE9, 0xF0],
            sidebar_fg: [0x2E, 0x34, 0x40],
            sidebar_muted: [0x5E, 0x67, 0x79],
            sidebar_selected: [0xD8, 0xDE, 0xE9],
            sidebar_hover: [0xDF, 0xE4, 0xEC],
            border: [0xD0, 0xD7, 0xE3],
            border_strong: [0xB8, 0xC2, 0xD4],
            secondary: [0xE2, 0xE6, 0xEE],
            card: [0xF7, 0xF9, 0xFB],
            bubble: [0xE5, 0xE9, 0xF0],
            primary: [0x5E, 0x81, 0xAC],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0x5E, 0x81, 0xAC],
            accent_soft: [0xDC, 0xE6, 0xF2],
            rail: [0xD0, 0xD7, 0xE3],
            link: [0x46, 0x68, 0x91],
            ok: [0x5B, 0x7D, 0x47],
            warn: [0x9C, 0x72, 0x28],
            danger: [0xA9, 0x44, 0x4E],
            danger_bg: [0xF6, 0xE4, 0xE6],
            shadow: [46, 52, 64, 18],
        },
        dark: ThemePalette {
            bg: [0x2E, 0x34, 0x40],
            fg: [0xEC, 0xEF, 0xF4],
            body: [0xD8, 0xDE, 0xE9],
            muted_fg: [0x9E, 0xA7, 0xB8],
            sidebar: [0x27, 0x2C, 0x36],
            sidebar_fg: [0xE5, 0xE9, 0xF0],
            sidebar_muted: [0x98, 0xA2, 0xB3],
            sidebar_selected: [0x43, 0x4C, 0x5E],
            sidebar_hover: [0x3B, 0x42, 0x52],
            border: [0x3E, 0x46, 0x56],
            border_strong: [0x4C, 0x56, 0x6A],
            secondary: [0x3B, 0x42, 0x52],
            card: [0x35, 0x3C, 0x4A],
            bubble: [0x24, 0x29, 0x33],
            primary: [0x88, 0xC0, 0xD0],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0x88, 0xC0, 0xD0],
            accent_soft: [0x2B, 0x3D, 0x47],
            rail: [0x3E, 0x46, 0x56],
            link: [0x8F, 0xBC, 0xBB],
            ok: [0xA3, 0xBE, 0x8C],
            warn: [0xEB, 0xCB, 0x8B],
            danger: [0xBF, 0x61, 0x6A],
            danger_bg: [0x3E, 0x29, 0x2E],
            shadow: [18, 21, 28, 130],
        },
    },
    // 6. Everforest (Dark & Warm Light)
    BuiltinPreset {
        id: "everforest",
        label: "Everforest",
        description_en: "Comfortable forest-green tones designed for long reading sessions.",
        description_vi: "Tông xanh rừng trầm dịu, đỡ mỏi mắt khi làm việc và đọc lâu.",
        mode: "dark",
        light: ThemePalette {
            bg: [0xFD, 0xF6, 0xE3],
            fg: [0x5C, 0x6A, 0x72],
            body: [0x48, 0x56, 0x5E],
            muted_fg: [0x70, 0x7E, 0x77],
            sidebar: [0xF4, 0xF0, 0xD9],
            sidebar_fg: [0x4E, 0x5C, 0x64],
            sidebar_muted: [0x70, 0x7E, 0x77],
            sidebar_selected: [0xE6, 0xE2, 0xCC],
            sidebar_hover: [0xED, 0xE9, 0xD4],
            border: [0xE0, 0xDC, 0xC7],
            border_strong: [0xC8, 0xC4, 0xAD],
            secondary: [0xF0, 0xEB, 0xD4],
            card: [0xFF, 0xFD, 0xF5],
            bubble: [0xF1, 0xED, 0xD8],
            primary: [0x8D, 0xA1, 0x01],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0x8D, 0xA1, 0x01],
            accent_soft: [0xEC, 0xEF, 0xD3],
            rail: [0xE0, 0xDC, 0xC7],
            link: [0x29, 0x71, 0x99],
            ok: [0x5F, 0x7A, 0x00],
            warn: [0xA3, 0x68, 0x00],
            danger: [0xC9, 0x3E, 0x43],
            danger_bg: [0xF9, 0xE6, 0xE5],
            shadow: [92, 106, 114, 18],
        },
        dark: ThemePalette {
            bg: [0x2D, 0x35, 0x3B],
            fg: [0xD3, 0xC6, 0xAA],
            body: [0xC9, 0xBF, 0xA5],
            muted_fg: [0x9D, 0xA9, 0xA0],
            sidebar: [0x23, 0x2A, 0x2E],
            sidebar_fg: [0xD3, 0xC6, 0xAA],
            sidebar_muted: [0x8B, 0x96, 0x8F],
            sidebar_selected: [0x3D, 0x48, 0x4D],
            sidebar_hover: [0x34, 0x3F, 0x44],
            border: [0x3D, 0x48, 0x4D],
            border_strong: [0x4F, 0x58, 0x5E],
            secondary: [0x37, 0x42, 0x47],
            card: [0x34, 0x3F, 0x44],
            bubble: [0x23, 0x2A, 0x2E],
            primary: [0xA7, 0xC0, 0x80],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0xA7, 0xC0, 0x80],
            accent_soft: [0x33, 0x40, 0x31],
            rail: [0x3D, 0x48, 0x4D],
            link: [0x7F, 0xBB, 0xB3],
            ok: [0xA7, 0xC0, 0x80],
            warn: [0xDB, 0xBC, 0x7F],
            danger: [0xE6, 0x7E, 0x80],
            danger_bg: [0x42, 0x2D, 0x31],
            shadow: [18, 22, 25, 135],
        },
    },
    // 7. Gruvbox Material (Dark & Light)
    BuiltinPreset {
        id: "gruvbox",
        label: "Gruvbox Material",
        description_en: "Retro warm earthy surfaces with burnt orange highlights.",
        description_vi: "Phong cách retro ấm áp với điểm nhấn cam đất Gruvbox Material.",
        mode: "dark",
        light: ThemePalette {
            bg: [0xFB, 0xF1, 0xC7],
            fg: [0x3C, 0x38, 0x36],
            body: [0x45, 0x3F, 0x3B],
            muted_fg: [0x66, 0x5C, 0x54],
            sidebar: [0xF2, 0xE5, 0xBC],
            sidebar_fg: [0x3C, 0x38, 0x36],
            sidebar_muted: [0x66, 0x5C, 0x54],
            sidebar_selected: [0xE0, 0xD3, 0xAA],
            sidebar_hover: [0xE9, 0xDD, 0xB6],
            border: [0xDF, 0xD2, 0xAA],
            border_strong: [0xC5, 0xB7, 0x90],
            secondary: [0xEF, 0xE3, 0xBC],
            card: [0xFF, 0xF8, 0xDB],
            bubble: [0xF0, 0xE4, 0xBC],
            primary: [0xAF, 0x3A, 0x03],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0xAF, 0x3A, 0x03],
            accent_soft: [0xF5, 0xE0, 0xCE],
            rail: [0xDF, 0xD2, 0xAA],
            link: [0x07, 0x66, 0x78],
            ok: [0x55, 0x6B, 0x0E],
            warn: [0x9A, 0x66, 0x00],
            danger: [0xA5, 0x22, 0x1C],
            danger_bg: [0xF8, 0xDF, 0xDC],
            shadow: [60, 56, 54, 20],
        },
        dark: ThemePalette {
            bg: [0x28, 0x28, 0x28],
            fg: [0xD4, 0xBE, 0x98],
            body: [0xC8, 0xB4, 0x90],
            muted_fg: [0xA8, 0x99, 0x84],
            sidebar: [0x1D, 0x20, 0x21],
            sidebar_fg: [0xD4, 0xBE, 0x98],
            sidebar_muted: [0x9A, 0x8C, 0x78],
            sidebar_selected: [0x3C, 0x38, 0x36],
            sidebar_hover: [0x32, 0x30, 0x2F],
            border: [0x3C, 0x38, 0x36],
            border_strong: [0x50, 0x49, 0x45],
            secondary: [0x36, 0x33, 0x31],
            card: [0x32, 0x30, 0x2F],
            bubble: [0x1D, 0x20, 0x21],
            primary: [0xE7, 0x8A, 0x4E],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0xE7, 0x8A, 0x4E],
            accent_soft: [0x3E, 0x2C, 0x22],
            rail: [0x3C, 0x38, 0x36],
            link: [0x89, 0xB4, 0x82],
            ok: [0xA9, 0xB6, 0x65],
            warn: [0xD8, 0xA6, 0x57],
            danger: [0xEA, 0x69, 0x62],
            danger_bg: [0x3E, 0x24, 0x22],
            shadow: [12, 12, 12, 140],
        },
    },
    // 8. One Dark Pro (One Dark & One Light)
    BuiltinPreset {
        id: "one-dark",
        label: "One Dark Pro",
        description_en: "Balanced slate gray dark and clean One Light with sky-blue accent.",
        description_vi: "Nền xám xanh cân bằng kiểu Atom One Dark Pro & One Light sạch sẽ.",
        mode: "dark",
        light: ThemePalette {
            bg: [0xFA, 0xFA, 0xFA],
            fg: [0x38, 0x3A, 0x42],
            body: [0x3F, 0x42, 0x4A],
            muted_fg: [0x69, 0x6C, 0x77],
            sidebar: [0xF0, 0xF0, 0xF2],
            sidebar_fg: [0x38, 0x3A, 0x42],
            sidebar_muted: [0x69, 0x6C, 0x77],
            sidebar_selected: [0xDF, 0xE1, 0xE6],
            sidebar_hover: [0xE8, 0xE9, 0xEC],
            border: [0xE0, 0xE1, 0xE4],
            border_strong: [0xC8, 0xCA, 0xD0],
            secondary: [0xEF, 0xEF, 0xF1],
            card: [0xFF, 0xFF, 0xFF],
            bubble: [0xF0, 0xF0, 0xF2],
            primary: [0x40, 0x78, 0xF2],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0x40, 0x78, 0xF2],
            accent_soft: [0xE6, 0xEE, 0xFE],
            rail: [0xE0, 0xE1, 0xE4],
            link: [0x2B, 0x62, 0xD9],
            ok: [0x3E, 0x8E, 0x3A],
            warn: [0x9A, 0x6E, 0x00],
            danger: [0xC9, 0x3A, 0x2E],
            danger_bg: [0xFC, 0xE8, 0xE6],
            shadow: [56, 58, 66, 18],
        },
        dark: ThemePalette {
            bg: [0x28, 0x2C, 0x34],
            fg: [0xAB, 0xB2, 0xBF],
            body: [0xC4, 0xCA, 0xD4],
            muted_fg: [0x8B, 0x92, 0xA0],
            sidebar: [0x21, 0x25, 0x2B],
            sidebar_fg: [0xAB, 0xB2, 0xBF],
            sidebar_muted: [0x84, 0x8B, 0x98],
            sidebar_selected: [0x35, 0x3B, 0x45],
            sidebar_hover: [0x2C, 0x31, 0x3A],
            border: [0x3B, 0x40, 0x48],
            border_strong: [0x4B, 0x52, 0x63],
            secondary: [0x33, 0x38, 0x42],
            card: [0x2E, 0x32, 0x3B],
            bubble: [0x21, 0x25, 0x2B],
            primary: [0x61, 0xAF, 0xEF],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0x61, 0xAF, 0xEF],
            accent_soft: [0x23, 0x33, 0x44],
            rail: [0x3B, 0x40, 0x48],
            link: [0x56, 0xB6, 0xC2],
            ok: [0x98, 0xC3, 0x79],
            warn: [0xE5, 0xC0, 0x7B],
            danger: [0xE0, 0x6C, 0x75],
            danger_bg: [0x3E, 0x26, 0x2A],
            shadow: [12, 14, 18, 135],
        },
    },
    // 9. Vesper (Obsidian Dark & Warm Paper Light)
    BuiltinPreset {
        id: "vesper",
        label: "Vesper",
        description_en: "Minimal obsidian dark with peach-amber glow, plus warm paper light.",
        description_vi: "Tối giản nền đen obsidian nhấn cam đào ấm, kèm bản giấy sáng.",
        mode: "dark",
        light: ThemePalette {
            bg: [0xFA, 0xF8, 0xF5],
            fg: [0x18, 0x18, 0x1B],
            body: [0x2B, 0x2B, 0x30],
            muted_fg: [0x6B, 0x67, 0x60],
            sidebar: [0xF2, 0xEE, 0xE8],
            sidebar_fg: [0x27, 0x27, 0x2A],
            sidebar_muted: [0x6B, 0x67, 0x60],
            sidebar_selected: [0xE4, 0xDD, 0xD3],
            sidebar_hover: [0xEB, 0xE6, 0xDE],
            border: [0xE4, 0xDF, 0xD6],
            border_strong: [0xCF, 0xC8, 0xBC],
            secondary: [0xEF, 0xEC, 0xE6],
            card: [0xFF, 0xFF, 0xFF],
            bubble: [0xF1, 0xED, 0xE7],
            primary: [0xC2, 0x5E, 0x00],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0xC2, 0x5E, 0x00],
            accent_soft: [0xFA, 0xEB, 0xDC],
            rail: [0xE4, 0xDF, 0xD6],
            link: [0xA6, 0x50, 0x00],
            ok: [0x15, 0x80, 0x59],
            warn: [0x9A, 0x5B, 0x00],
            danger: [0xC9, 0x3A, 0x3A],
            danger_bg: [0xFC, 0xEA, 0xEA],
            shadow: [24, 24, 27, 16],
        },
        dark: ThemePalette {
            bg: [0x10, 0x10, 0x10],
            fg: [0xFF, 0xFF, 0xFF],
            body: [0xDC, 0xDC, 0xDC],
            muted_fg: [0xA0, 0xA0, 0xA0],
            sidebar: [0x0A, 0x0A, 0x0A],
            sidebar_fg: [0xD4, 0xD4, 0xD4],
            sidebar_muted: [0x8E, 0x8E, 0x8E],
            sidebar_selected: [0x26, 0x26, 0x26],
            sidebar_hover: [0x1C, 0x1C, 0x1C],
            border: [0x26, 0x26, 0x26],
            border_strong: [0x3D, 0x3D, 0x3D],
            secondary: [0x1F, 0x1F, 0x1F],
            card: [0x18, 0x18, 0x18],
            bubble: [0x14, 0x14, 0x14],
            primary: [0xFF, 0xC7, 0x99],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0xFF, 0xC7, 0x99],
            accent_soft: [0x2E, 0x24, 0x1C],
            rail: [0x26, 0x26, 0x26],
            link: [0x99, 0xFF, 0xE4],
            ok: [0x99, 0xFF, 0xE4],
            warn: [0xFF, 0xC7, 0x99],
            danger: [0xFF, 0x80, 0x80],
            danger_bg: [0x33, 0x1B, 0x1B],
            shadow: [0, 0, 0, 150],
        },
    },
    // 10. Sakura (Blossom Light & Twilight Dark)
    BuiltinPreset {
        id: "sakura",
        label: "Sakura",
        description_en: "Soft cherry-blossom light theme paired with twilight plum dark.",
        description_vi: "Sắc hồng hoa anh đào dịu nhẹ (sáng) & tím mận hoàng hôn (tối).",
        mode: "light",
        light: ThemePalette {
            bg: [0xFF, 0xF7, 0xF9],
            fg: [0x2D, 0x1B, 0x24],
            body: [0x3D, 0x27, 0x32],
            muted_fg: [0x7A, 0x5C, 0x6A],
            sidebar: [0xFB, 0xEC, 0xEF],
            sidebar_fg: [0x3B, 0x25, 0x30],
            sidebar_muted: [0x7A, 0x5C, 0x6A],
            sidebar_selected: [0xF0, 0xD4, 0xDE],
            sidebar_hover: [0xF6, 0xE0, 0xE8],
            border: [0xED, 0xD4, 0xDD],
            border_strong: [0xDB, 0xB5, 0xC3],
            secondary: [0xF6, 0xE7, 0xEC],
            card: [0xFF, 0xFF, 0xFF],
            bubble: [0xF7, 0xE9, 0xEE],
            primary: [0xD9, 0x46, 0x8F],
            primary_fg: [0xFF, 0xFF, 0xFF],
            accent: [0xD9, 0x46, 0x8F],
            accent_soft: [0xFC, 0xE5, 0xF0],
            rail: [0xED, 0xD4, 0xDD],
            link: [0xB8, 0x2E, 0x74],
            ok: [0x15, 0x80, 0x59],
            warn: [0x9A, 0x60, 0x00],
            danger: [0xC4, 0x31, 0x4B],
            danger_bg: [0xFD, 0xE6, 0xEA],
            shadow: [45, 27, 36, 16],
        },
        dark: ThemePalette {
            bg: [0x1E, 0x15, 0x1B],
            fg: [0xFC, 0xE7, 0xF3],
            body: [0xEA, 0xD5, 0xE2],
            muted_fg: [0xB2, 0x94, 0xA6],
            sidebar: [0x17, 0x0F, 0x14],
            sidebar_fg: [0xF2, 0xDC, 0xE8],
            sidebar_muted: [0xA3, 0x86, 0x97],
            sidebar_selected: [0x35, 0x23, 0x2E],
            sidebar_hover: [0x29, 0x1B, 0x24],
            border: [0x38, 0x25, 0x30],
            border_strong: [0x52, 0x37, 0x47],
            secondary: [0x30, 0x20, 0x2A],
            card: [0x26, 0x1A, 0x22],
            bubble: [0x18, 0x10, 0x15],
            primary: [0xF4, 0x72, 0xB6],
            primary_fg: [0x14, 0x14, 0x13],
            accent: [0xF4, 0x72, 0xB6],
            accent_soft: [0x3E, 0x21, 0x33],
            rail: [0x38, 0x25, 0x30],
            link: [0xF9, 0xA8, 0xD4],
            ok: [0x5E, 0xEA, 0xD4],
            warn: [0xFC, 0xD3, 0x4D],
            danger: [0xFB, 0x71, 0x85],
            danger_bg: [0x3E, 0x1E, 0x28],
            shadow: [12, 8, 11, 140],
        },
    },
];

fn find_builtin(id: &str) -> Option<&'static BuiltinPreset> {
    BUILTINS.iter().find(|b| b.id.eq_ignore_ascii_case(id))
}

fn is_builtin(id: &str) -> bool {
    find_builtin(id).is_some()
}

// ------------------------------------------------------------ color & WCAG math

/// Formats an RGB triplet as uppercase `#RRGGBB`.
pub fn format_hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// Formats an RGBA tuple as uppercase `#RRGGBBAA`.
pub fn format_hex_rgba(c: [u8; 4]) -> String {
    format!("#{:02X}{:02X}{:02X}{:02X}", c[0], c[1], c[2], c[3])
}

/// Parses `#rgb`, `#rrggbb`, or `#rrggbbaa` (case-insensitive) into `[r, g, b, a]`.
pub fn parse_hex_rgba(raw: &str) -> Result<[u8; 4], String> {
    let s = raw.trim();
    let hex = s.strip_prefix('#').unwrap_or(s);
    let digit = |b: u8| -> Result<u8, String> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(format!("invalid hex color '{raw}'")),
        }
    };
    let bytes = hex.as_bytes();
    match bytes.len() {
        3 => {
            let r = digit(bytes[0])?;
            let g = digit(bytes[1])?;
            let b = digit(bytes[2])?;
            Ok([r * 17, g * 17, b * 17, 255])
        }
        6 => Ok([
            digit(bytes[0])? * 16 + digit(bytes[1])?,
            digit(bytes[2])? * 16 + digit(bytes[3])?,
            digit(bytes[4])? * 16 + digit(bytes[5])?,
            255,
        ]),
        8 => Ok([
            digit(bytes[0])? * 16 + digit(bytes[1])?,
            digit(bytes[2])? * 16 + digit(bytes[3])?,
            digit(bytes[4])? * 16 + digit(bytes[5])?,
            digit(bytes[6])? * 16 + digit(bytes[7])?,
        ]),
        _ => Err(format!("invalid hex color '{raw}' (expected #rgb, #rrggbb, or #rrggbbaa)")),
    }
}

/// Parses `#rgb`, `#rrggbb`, or `#rrggbbaa` (case-insensitive) into `[r, g, b]`.
pub fn parse_hex(raw: &str) -> Result<[u8; 3], String> {
    let [r, g, b, _] = parse_hex_rgba(raw)?;
    Ok([r, g, b])
}

/// WCAG 2.1 relative luminance (`0.0` black .. `1.0` white).
pub fn relative_luminance(c: [u8; 3]) -> f64 {
    let ch = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(c[0]) + 0.7152 * ch(c[1]) + 0.0722 * ch(c[2])
}

/// WCAG 2.1 contrast ratio (`1.0` .. `21.0`).
pub fn contrast_ratio(a: [u8; 3], b: [u8; 3]) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Picks crisp readable ink (`#FFFFFF`, `#141413`, or `#11111B`) against `bg`.
fn best_ink(bg: [u8; 3]) -> [u8; 3] {
    let candidates = [[0xFF, 0xFF, 0xFF], [0x14, 0x14, 0x13], [0x11, 0x11, 0x1B]];
    candidates
        .into_iter()
        .max_by(|a, b| contrast_ratio(*a, bg).total_cmp(&contrast_ratio(*b, bg)))
        .unwrap_or([0xFF, 0xFF, 0xFF])
}

fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| -> u8 { ((x as f32) + ((y as f32) - (x as f32)) * t).round().clamp(0.0, 255.0) as u8 };
    [ch(a[0], b[0]), ch(a[1], b[1]), ch(a[2], b[2])]
}

fn ensure_min_contrast(color: [u8; 3], bg: [u8; 3], min_ratio: f64, fallback_target: [u8; 3]) -> [u8; 3] {
    if contrast_ratio(color, bg) >= min_ratio {
        return color;
    }
    for step in 1..=10 {
        let candidate = mix(color, fallback_target, step as f32 * 0.1);
        if contrast_ratio(candidate, bg) >= min_ratio {
            return candidate;
        }
    }
    fallback_target
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Checks WCAG 2.1 contrast ratios for a palette and returns ratios + warnings.
pub fn contrast_report(p: &ThemePalette, label: &str) -> (Value, Vec<String>) {
    let fg_bg = contrast_ratio(p.fg, p.bg);
    let body_card = contrast_ratio(p.body, p.card);
    let primary_fg_primary = contrast_ratio(p.primary_fg, p.primary);
    let link_bg = contrast_ratio(p.link, p.bg);

    let mut warnings = Vec::new();
    if fg_bg < 4.5 {
        warnings.push(format!("{label}: fg/bg contrast is {:.2}:1 (< 4.5:1 WCAG AA)", fg_bg));
    }
    if body_card < 4.5 {
        warnings.push(format!("{label}: body/card contrast is {:.2}:1 (< 4.5:1 WCAG AA)", body_card));
    }
    if primary_fg_primary < 3.0 {
        warnings.push(format!("{label}: primary_fg/primary contrast is {:.2}:1 (< 3.0:1)", primary_fg_primary));
    }
    if link_bg < 3.0 {
        warnings.push(format!("{label}: link/bg contrast is {:.2}:1 (< 3.0:1)", link_bg));
    }
    let report = json!({
        "fgBg": round2(fg_bg),
        "bodyCard": round2(body_card),
        "primaryFgPrimary": round2(primary_fg_primary),
        "linkBg": round2(link_bg),
        "warnings": warnings,
    });
    (report, warnings)
}

// ------------------------------------------------------------ JSONC parsing

/// Strips `//` line comments outside strings and trailing commas before `}` or `]`.
pub fn parse_jsonc(input: &str) -> Result<Value, String> {
    let s = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = s.as_bytes();
    let mut no_comments = String::with_capacity(s.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let ch = s[i..].chars().next().unwrap();
        let len = ch.len_utf8();
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += len;
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
            i += len;
            continue;
        }
        if ch == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            // Skip until newline, preserving the newline itself.
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        no_comments.push(ch);
        i += len;
    }

    // Strip trailing commas before `}` or `]` outside strings.
    let mut cleaned = String::with_capacity(no_comments.len());
    let nb = no_comments.as_bytes();
    let mut j = 0;
    in_string = false;
    escaped = false;
    while j < nb.len() {
        let ch = no_comments[j..].chars().next().unwrap();
        let len = ch.len_utf8();
        if in_string {
            cleaned.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            j += len;
            continue;
        }
        if ch == '"' {
            in_string = true;
            cleaned.push(ch);
            j += len;
            continue;
        }
        if ch == ',' {
            let mut k = j + len;
            while k < nb.len() && matches!(nb[k], b' ' | b'\t' | b'\r' | b'\n') {
                k += 1;
            }
            if k < nb.len() && matches!(nb[k], b'}' | b']') {
                j += len;
                continue;
            }
        }
        cleaned.push(ch);
        j += len;
    }

    serde_json::from_str(&cleaned).map_err(|e| format!("invalid theme JSON: {e}"))
}

// ------------------------------------------------------------ palette serde & derivation

fn palette_to_hex_json(p: &ThemePalette) -> Value {
    json!({
        "bg": format_hex(p.bg),
        "fg": format_hex(p.fg),
        "body": format_hex(p.body),
        "muted_fg": format_hex(p.muted_fg),
        "sidebar": format_hex(p.sidebar),
        "sidebar_fg": format_hex(p.sidebar_fg),
        "sidebar_muted": format_hex(p.sidebar_muted),
        "sidebar_selected": format_hex(p.sidebar_selected),
        "sidebar_hover": format_hex(p.sidebar_hover),
        "border": format_hex(p.border),
        "border_strong": format_hex(p.border_strong),
        "secondary": format_hex(p.secondary),
        "card": format_hex(p.card),
        "bubble": format_hex(p.bubble),
        "primary": format_hex(p.primary),
        "primary_fg": format_hex(p.primary_fg),
        "accent": format_hex(p.accent),
        "accent_soft": format_hex(p.accent_soft),
        "rail": format_hex(p.rail),
        "link": format_hex(p.link),
        "ok": format_hex(p.ok),
        "warn": format_hex(p.warn),
        "danger": format_hex(p.danger),
        "danger_bg": format_hex(p.danger_bg),
        "shadow": format_hex_rgba(p.shadow),
    })
}

fn parse_rgb_value(v: &Value) -> Result<[u8; 3], String> {
    if let Some(s) = v.as_str() {
        return parse_hex(s);
    }
    if let Some(arr) = v.as_array() {
        if arr.len() >= 3 {
            let chan = |idx: usize| -> Result<u8, String> {
                let n = arr[idx].as_u64().ok_or_else(|| "color channel must be 0..=255".to_string())?;
                u8::try_from(n).map_err(|_| "color channel must be 0..=255".to_string())
            };
            return Ok([chan(0)?, chan(1)?, chan(2)?]);
        }
    }
    Err("color must be a hex string or [r, g, b] array".to_string())
}

fn parse_rgba_value(v: &Value) -> Result<[u8; 4], String> {
    if let Some(s) = v.as_str() {
        return parse_hex_rgba(s);
    }
    if let Some(arr) = v.as_array() {
        if arr.len() == 4 {
            let chan = |idx: usize| -> Result<u8, String> {
                let n = arr[idx].as_u64().ok_or_else(|| "shadow channel must be 0..=255".to_string())?;
                u8::try_from(n).map_err(|_| "shadow channel must be 0..=255".to_string())
            };
            return Ok([chan(0)?, chan(1)?, chan(2)?, chan(3)?]);
        }
    }
    Err("shadow must be a #rrggbbaa hex string or [r, g, b, a] array".to_string())
}

fn seed_rgb(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Result<Option<[u8; 3]>, String> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if !v.is_null() {
                return parse_rgb_value(v).map(Some).map_err(|e| format!("field '{k}': {e}"));
            }
        }
    }
    Ok(None)
}

fn seed_rgba(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Result<Option<[u8; 4]>, String> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if !v.is_null() {
                return parse_rgba_value(v).map(Some).map_err(|e| format!("field '{k}': {e}"));
            }
        }
    }
    Ok(None)
}

/// Derives all 25 [`ThemePalette`] tokens from core or partial seed colors.
///
/// Accepts camelCase and snake_case keys (`background`/`bg`, `foreground`/`fg`,
/// `primary`, `primaryForeground`/`primary_fg`, `accent`, `accentSoft`/`accent_soft`,
/// `sidebar`, `card`, `bubble`, `secondary`, `border`, `borderStrong`/`border_strong`,
/// `body`, `mutedForeground`/`muted_fg`, `link`, `success`/`ok`, `warning`/`warn`,
/// `error`/`danger`, `dangerBg`/`danger_bg`, `rail`, `shadow`, plus sidebar variants).
/// The name a theme's file uses counts last: [`change_palette`] lays what is asked
/// for over the colours of the file.
pub fn derive_palette(seeds: &Value, dark: bool) -> Result<ThemePalette, String> {
    let obj = seeds.as_object().ok_or_else(|| "seeds must be a JSON object".to_string())?;
    let base = if dark { BUILTINS[0].dark } else { BUILTINS[0].light };

    let bg = seed_rgb(obj, &["background", "bg"])?.unwrap_or(base.bg);
    let fg = seed_rgb(obj, &["foreground", "fg"])?.unwrap_or(if dark { [0xF5, 0xF5, 0xF3] } else { [0x18, 0x18, 0x1B] });
    let primary = seed_rgb(obj, &["primary"])?.unwrap_or(base.primary);
    let accent = seed_rgb(obj, &["accent"])?.unwrap_or(primary);

    let (body_d, muted_d, sidebar_d, sidebar_fg_d, sidebar_muted_d, card_d, bubble_d, secondary_d, border_d, border_strong_d, accent_soft_d, link_d, ok_d, warn_d, danger_d, danger_bg_d, shadow_d) =
        if dark {
            let sidebar = mix(bg, [0, 0, 0], 0.22);
            let danger = [0xE8, 0x71, 0x71];
            (
                mix(fg, bg, 0.14),
                mix(fg, bg, 0.42),
                sidebar,
                mix(fg, bg, 0.18),
                mix(fg, bg, 0.46),
                mix(bg, fg, 0.05),
                mix(bg, [0, 0, 0], 0.26),
                mix(bg, fg, 0.09),
                mix(bg, fg, 0.13),
                mix(bg, fg, 0.22),
                mix(bg, accent, 0.20),
                ensure_min_contrast(mix(primary, [255, 255, 255], 0.18), bg, 4.5, fg),
                [0x34, 0xD3, 0x99],
                [0xE0, 0xA8, 0x4A],
                danger,
                mix(bg, danger, 0.20),
                [0, 0, 0, 130],
            )
        } else {
            let sidebar = mix(bg, fg, 0.04);
            let danger = [0xC9, 0x3A, 0x3A];
            (
                mix(fg, bg, 0.12),
                mix(fg, bg, 0.40),
                sidebar,
                mix(fg, bg, 0.16),
                mix(fg, bg, 0.42),
                mix(bg, [255, 255, 255], 0.65),
                mix(bg, fg, 0.06),
                mix(bg, fg, 0.06),
                mix(bg, fg, 0.11),
                mix(bg, fg, 0.20),
                mix(bg, accent, 0.14),
                ensure_min_contrast(mix(primary, [0, 0, 0], 0.16), bg, 4.5, fg),
                [0x15, 0x80, 0x59],
                [0xA1, 0x62, 0x07],
                danger,
                mix(bg, danger, 0.12),
                [fg[0], fg[1], fg[2], 18],
            )
        };

    let sidebar = seed_rgb(obj, &["sidebar"])?.unwrap_or(sidebar_d);
    let border = seed_rgb(obj, &["border"])?.unwrap_or(border_d);
    let danger = seed_rgb(obj, &["error", "danger"])?.unwrap_or(danger_d);
    let primary_fg = seed_rgb(obj, &["primaryForeground", "primary_foreground", "primaryFg", "primary_fg"])?.unwrap_or_else(|| best_ink(primary));

    Ok(ThemePalette {
        bg,
        fg,
        body: seed_rgb(obj, &["body"])?.unwrap_or(body_d),
        muted_fg: seed_rgb(obj, &["mutedForeground", "muted_foreground", "mutedFg", "muted_fg"])?.unwrap_or(muted_d),
        sidebar,
        sidebar_fg: seed_rgb(obj, &["sidebarForeground", "sidebar_foreground", "sidebarFg", "sidebar_fg"])?.unwrap_or(sidebar_fg_d),
        sidebar_muted: seed_rgb(obj, &["sidebarMuted", "sidebar_muted"])?.unwrap_or(sidebar_muted_d),
        sidebar_selected: seed_rgb(obj, &["sidebarSelected", "sidebar_selected"])?.unwrap_or_else(|| {
            if dark {
                mix(sidebar, fg, 0.14)
            } else {
                mix(sidebar, fg, 0.10)
            }
        }),
        sidebar_hover: seed_rgb(obj, &["sidebarHover", "sidebar_hover"])?.unwrap_or_else(|| {
            if dark {
                mix(sidebar, fg, 0.08)
            } else {
                mix(sidebar, fg, 0.05)
            }
        }),
        border,
        border_strong: seed_rgb(obj, &["borderStrong", "border_strong"])?.unwrap_or(border_strong_d),
        secondary: seed_rgb(obj, &["secondary"])?.unwrap_or(secondary_d),
        card: seed_rgb(obj, &["card"])?.unwrap_or(card_d),
        bubble: seed_rgb(obj, &["bubble"])?.unwrap_or(bubble_d),
        primary,
        primary_fg,
        accent,
        accent_soft: seed_rgb(obj, &["accentSoft", "accent_soft"])?.unwrap_or(accent_soft_d),
        rail: seed_rgb(obj, &["rail"])?.unwrap_or(border),
        link: seed_rgb(obj, &["link"])?.unwrap_or(link_d),
        ok: seed_rgb(obj, &["success", "ok"])?.unwrap_or(ok_d),
        warn: seed_rgb(obj, &["warning", "warn"])?.unwrap_or(warn_d),
        danger,
        danger_bg: seed_rgb(obj, &["dangerBg", "errorBg", "error_bg", "danger_bg"])?.unwrap_or(danger_bg_d),
        shadow: seed_rgba(obj, &["shadow"])?.unwrap_or(shadow_d),
    })
}

/// A primary or accent colour for the other half of its theme: paler in a dark one,
/// deeper in a light one.
fn turned(color: [u8; 3], dark: bool) -> [u8; 3] {
    if dark {
        mix(color, [255, 255, 255], 0.14)
    } else {
        mix(color, [0, 0, 0], 0.18)
    }
}

/// `color` so that it is seen on the usual background of that half.
fn seen_on(color: [u8; 3], dark: bool) -> [u8; 3] {
    if dark {
        ensure_min_contrast(color, [0x1B, 0x1D, 0x22], 3.0, [0xE5, 0xE7, 0xEB])
    } else {
        ensure_min_contrast(color, [0xFA, 0xFA, 0xF9], 3.0, [0x18, 0x18, 0x1B])
    }
}

/// Builds a harmonious opposite-polarity palette from a single seed palette.
fn counterpart_palette(seeds: &Value, source_dark: bool) -> Result<ThemePalette, String> {
    let source = derive_palette(seeds, source_dark)?;
    let target_dark = !source_dark;
    let obj = seeds.as_object();
    let accent = obj
        .and_then(|o| seed_rgb(o, &["accent"]).ok().flatten())
        .unwrap_or(source.accent);
    let primary = seen_on(turned(source.primary, target_dark), target_dark);
    let (bg, fg) = if target_dark {
        (mix([0x18, 0x19, 0x1D], source.primary, 0.05), [0xF3, 0xF4, 0xF6])
    } else {
        (mix([0xFA, 0xFA, 0xF9], source.primary, 0.04), [0x1A, 0x1A, 0x1E])
    };
    let pair = json!({
        "background": format_hex(bg),
        "foreground": format_hex(fg),
        "primary": format_hex(primary),
        "accent": format_hex(turned(accent, target_dark)),
    });
    derive_palette(&pair, target_dark)
}

/// Resolves `(light, dark)` palettes from optional `light_seeds`, `dark_seeds`, and fallback `seeds`.
fn resolve_pair(
    seeds: Option<&Value>,
    light_seeds: Option<&Value>,
    dark_seeds: Option<&Value>,
) -> Result<(ThemePalette, ThemePalette, Option<bool>), String> {
    match (light_seeds, dark_seeds, seeds) {
        (Some(l), Some(d), _) => Ok((derive_palette(l, false)?, derive_palette(d, true)?, None)),
        (Some(l), None, _) => Ok((derive_palette(l, false)?, counterpart_palette(l, false)?, Some(false))),
        (None, Some(d), _) => Ok((counterpart_palette(d, true)?, derive_palette(d, true)?, Some(true))),
        (None, None, Some(s)) => {
            let obj = s.as_object().ok_or_else(|| "seeds must be a JSON object".to_string())?;
            let bg = seed_rgb(obj, &["background", "bg"])?;
            let is_dark = bg.map(|c| relative_luminance(c) < 0.35).unwrap_or(false);
            if is_dark {
                Ok((counterpart_palette(s, true)?, derive_palette(s, true)?, Some(true)))
            } else {
                Ok((derive_palette(s, false)?, counterpart_palette(s, false)?, Some(false)))
            }
        }
        (None, None, None) => Ok((BUILTINS[0].light, BUILTINS[0].dark, None)),
    }
}

/// Whether `seeds` names the three colours all others can follow from.
fn is_whole(seeds: &Value) -> bool {
    let named = |k: &str| seeds.get(k).is_some_and(|v| !v.is_null());
    (named("background") || named("bg")) && (named("foreground") || named("fg")) && named("primary")
}

/// The palette `old` with the colours `seeds` names. The others stay as they were,
/// but for those that only follow from one that changes (the words on a button,
/// links, a surface mixed from the background). A whole set makes a new palette.
fn change_palette(old: &ThemePalette, seeds: &Value, dark: bool) -> Result<ThemePalette, String> {
    const CORE: [&str; 3] = ["bg", "fg", "primary"];
    // These follow from the core, and others from them.
    const NEXT: [&str; 3] = ["accent", "sidebar", "border"];
    let named = seeds.as_object().ok_or_else(|| "seeds must be a JSON object".to_string())?;
    if is_whole(seeds) {
        return derive_palette(seeds, dark);
    }
    let file = palette_to_hex_json(old);
    let from = |keys: &[&str]| {
        let some: serde_json::Map<String, Value> = keys.iter().map(|k| (k.to_string(), file[*k].clone())).collect();
        derive_palette(&Value::Object(some), dark).map(|p| palette_to_hex_json(&p))
    };
    let (first, then) = (from(&CORE)?, from(&[CORE, NEXT].concat())?);
    // (The half a theme got from its other one may have an accent a shade off.)
    let accent_follows = seeds.get("primary").is_some_and(|v| !v.is_null()) && seen_on(old.accent, dark) == old.primary;
    let mut all = serde_json::Map::new();
    for (key, color) in file.as_object().into_iter().flatten() {
        let key = key.as_str();
        let follows = if NEXT.contains(&key) { &first[key] } else { &then[key] };
        if CORE.contains(&key) || follows != color && !(key == "accent" && accent_follows) {
            all.insert(key.to_string(), color.clone());
        }
    }
    // Words that were chosen for the old button stay while they can be read on the new one.
    if seed_rgb(named, &["primary"])?.is_some_and(|new| contrast_ratio(old.primary_fg, new) < 3.0) {
        all.remove("primary_fg");
    }
    all.extend(named.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())));
    derive_palette(&Value::Object(all), dark)
}

/// `(light, dark)` of a theme that is there, with the colours a call names: what it
/// leaves out stays. `mode` is the one the theme is seen in. The last value is the
/// mode they ask for (dark: `true`): that of a whole set, or of a background that
/// would not be seen in this one.
fn change_pair(old: &CustomTheme, mode: &str, seeds: Option<&Value>, light_seeds: Option<&Value>, dark_seeds: Option<&Value>) -> Result<(ThemePalette, ThemePalette, Option<bool>), String> {
    let (mut light, mut dark, mut asks) = (old.light, old.dark, None);
    match seeds.filter(|_| light_seeds.is_none() || dark_seeds.is_none()) {
        Some(s) if is_whole(s) => (light, dark, asks) = resolve_pair(Some(s), None, None)?,
        Some(s) => {
            let obj = s.as_object().ok_or_else(|| "seeds must be a JSON object".to_string())?;
            let is_dark = |keys: &[&str]| seed_rgb(obj, keys).map(|c| c.map(|c| relative_luminance(c) < 0.35));
            let background = is_dark(&["background", "bg"])?;
            let seen = match mode {
                "light" => Some(false),
                "dark" => Some(true),
                _ => match ON_SCREEN.load(std::sync::atomic::Ordering::Relaxed) {
                    0 => None,
                    half => Some(half == 2),
                },
            };
            // Without a background it is about the half that is seen. Where nobody knows
            // which one that is, pale words and dark surfaces are for the dark one.
            let words = is_dark(&["foreground", "fg", "body"])?.map(|d| !d);
            let surface = is_dark(&["sidebar", "card", "bubble", "secondary"])?;
            let in_dark = background.or(seen).or(words).or(surface).unwrap_or(false);
            asks = background.filter(|d| seen != Some(*d));

            let (half, other) = if in_dark { (&mut dark, &mut light) } else { (&mut light, &mut dark) };
            let was = half.primary;
            *half = change_palette(half, s, in_dark)?;
            // Buttons and marks change by day and by night, as in a new theme.
            let mut both = json!({});
            if half.primary != was {
                both["primary"] = json!(format_hex(seen_on(turned(half.primary, !in_dark), !in_dark)));
            }
            if let Some(accent) = seed_rgb(obj, &["accent"])? {
                both["accent"] = json!(format_hex(turned(accent, !in_dark)));
            }
            *other = change_palette(other, &both, !in_dark)?;
        }
        None => {}
    }
    if let Some(l) = light_seeds {
        light = change_palette(&light, l, false)?;
    }
    if let Some(d) = dark_seeds {
        dark = change_palette(&dark, d, true)?;
    }
    Ok((light, dark, asks))
}

// ------------------------------------------------------------ validation & paths

/// Directory where custom themes, `active.json`, and local wallpapers live.
pub fn themes_dir() -> PathBuf {
    crate::config::data_dir().join("themes")
}

fn active_path() -> PathBuf {
    themes_dir().join("active.json")
}

fn validate_slug(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 48 {
        return Err("theme id must be 1..=48 characters ([a-z0-9_-])".to_string());
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') {
        return Err(format!("invalid theme id '{raw}': use only [a-z0-9_-]"));
    }
    if s == "active" {
        return Err("theme id 'active' is reserved".to_string());
    }
    Ok(s)
}

fn slugify_label(label: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in label.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let cleaned = out.trim_matches('-').to_string();
    validate_slug(&cleaned)
}

fn normalize_mode(raw: &str) -> Result<String, String> {
    let m: String = raw.trim().nfc().collect::<String>().to_lowercase();
    match m.as_str() {
        "light" | "sáng" | "sang" => Ok("light".to_string()),
        "dark" | "tối" | "toi" => Ok("dark".to_string()),
        "system" | "auto" | "hệ thống" | "he thong" | "tự động" | "tu dong" => Ok("system".to_string()),
        _ => Err(format!("invalid mode '{raw}': expected 'light', 'dark', or 'system'")),
    }
}

fn clamp_font_scale(raw: f32) -> Result<f32, String> {
    if !raw.is_finite() {
        return Err("font_scale must be a finite number".to_string());
    }
    Ok(raw.clamp(MIN_FONT_SCALE, MAX_FONT_SCALE))
}

fn clamp_corner_radius(raw: u8) -> u8 {
    raw.clamp(MIN_CORNER_RADIUS, MAX_CORNER_RADIUS)
}

fn clamp_opacity(raw: f32) -> Result<f32, String> {
    if !raw.is_finite() {
        return Err("wallpaper_opacity must be a finite number".to_string());
    }
    Ok(raw.clamp(MIN_WALLPAPER_OPACITY, MAX_WALLPAPER_OPACITY))
}

fn has_allowed_image_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| ALLOWED_IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Validates a wallpaper path (relative to `<data>/themes/` or absolute regular image file).
fn validate_wallpaper_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("wallpaper path must not be empty".to_string());
    }
    let dir = themes_dir();
    let candidate = Path::new(trimmed);
    let target = if candidate.is_absolute() {
        let canon = fs::canonicalize(candidate).map_err(|e| format!("wallpaper file not found '{trimmed}': {e}"))?;
        if !canon.is_file() {
            return Err(format!("wallpaper path is not a regular file: '{trimmed}'"));
        }
        if !has_allowed_image_ext(&canon) {
            return Err(format!("unsupported wallpaper image type '{trimmed}' (allowed: png, jpg, jpeg, webp, bmp, gif)"));
        }
        canon
    } else {
        fs::create_dir_all(&dir).map_err(|e| format!("failed to create themes dir: {e}"))?;
        let canon_dir = fs::canonicalize(&dir).map_err(|e| format!("failed to resolve themes dir: {e}"))?;
        let joined = dir.join(candidate);
        let canon = fs::canonicalize(&joined).map_err(|e| format!("wallpaper file not found inside themes dir '{trimmed}': {e}"))?;
        if !canon.starts_with(&canon_dir) {
            return Err("relative wallpaper path must stay inside the themes directory".to_string());
        }
        if !canon.is_file() {
            return Err(format!("wallpaper path is not a regular file: '{trimmed}'"));
        }
        if !has_allowed_image_ext(&canon) {
            return Err(format!("unsupported wallpaper image type '{trimmed}' (allowed: png, jpg, jpeg, webp, bmp, gif)"));
        }
        canon
    };
    Ok(crate::workspaces::clean_win_path(&target))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_THEME_BYTES {
        return Err(format!("theme file exceeds {} KiB limit ({} bytes)", MAX_THEME_BYTES / 1024, bytes.len()));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write {}: {e}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to save {}: {e}", path.display()));
    }
    Ok(())
}

// ------------------------------------------------------------ persistence

fn read_active() -> ActiveState {
    let path = active_path();
    let Ok(meta) = fs::metadata(&path) else {
        return ActiveState::default();
    };
    if meta.len() as usize > MAX_THEME_BYTES {
        return ActiveState::default();
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return ActiveState::default();
    };
    let Ok(val) = parse_jsonc(&text) else {
        return ActiveState::default();
    };
    let mut state: ActiveState = serde_json::from_value(val).unwrap_or_default();
    if state.active.trim().is_empty() {
        state.active = default_theme_id();
    }
    if let Some(m) = state.mode.take() {
        state.mode = normalize_mode(&m).ok();
    }
    if let Some(fs_val) = state.font_scale.take() {
        state.font_scale = clamp_font_scale(fs_val).ok();
    }
    state.corner_radius = Some(clamp_corner_radius(state.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS)));
    if let Some(wp) = state.wallpaper.take() {
        if let (Ok(p), Ok(op)) = (validate_wallpaper_path(&wp.path), clamp_opacity(wp.opacity)) {
            state.wallpaper = Some(WallpaperState { path: p, opacity: op });
        }
    }
    state
}

impl ActiveState {
    /// Brings in a picture, or takes away the one that is there.
    fn set_wallpaper(&mut self, picture: Option<WallpaperState>) {
        self.wallpaper_cleared = picture.is_none();
        self.wallpaper = picture;
    }

    /// Takes away a picture that came with a theme; the owner's own stays.
    fn drop_wallpaper(&mut self) {
        if self.wallpaper.is_some() {
            self.set_wallpaper(None);
        }
    }
}

fn write_active(state: &ActiveState) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| format!("failed to serialize active theme: {e}"))?;
    atomic_write(&active_path(), &bytes)
}

fn load_custom_from_file(path: &Path) -> Result<CustomTheme, String> {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let file_slug = validate_slug(stem)?;
    if is_builtin(&file_slug) {
        return Err(format!("custom theme '{file_slug}' shadows a built-in preset"));
    }
    let meta = fs::metadata(path).map_err(|e| format!("stat failed: {e}"))?;
    if meta.len() as usize > MAX_THEME_BYTES {
        return Err(format!("theme file '{}' exceeds {} KiB limit", path.display(), MAX_THEME_BYTES / 1024));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("read failed: {e}"))?;
    let val = parse_jsonc(&text)?;
    let obj = val.as_object().ok_or_else(|| "theme file must contain a JSON object".to_string())?;

    let id = file_slug;
    let label = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id)
        .to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let light_v = obj.get("light").or_else(|| obj.get("lightSeeds")).or_else(|| obj.get("light_seeds"));
    let dark_v = obj.get("dark").or_else(|| obj.get("darkSeeds")).or_else(|| obj.get("dark_seeds"));
    let seeds_v = obj.get("seeds");
    let (light, dark, inferred_dark) = resolve_pair(seeds_v, light_v, dark_v)?;

    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .and_then(|m| normalize_mode(m).ok())
        .unwrap_or_else(|| match inferred_dark {
            Some(true) => "dark".to_string(),
            Some(false) => "light".to_string(),
            None => "system".to_string(),
        });
    let font_scale = obj
        .get("fontScale")
        .or_else(|| obj.get("font_scale"))
        .and_then(Value::as_f64)
        .and_then(|v| clamp_font_scale(v as f32).ok());
    let corner_radius = obj
        .get("cornerRadius")
        .or_else(|| obj.get("corner_radius"))
        .and_then(Value::as_u64)
        .map(|v| clamp_corner_radius(v.min(u8::MAX as u64) as u8));
    let wallpaper = obj.get("wallpaper").and_then(|w| {
        let p = w.get("path")?.as_str()?;
        let op = w.get("opacity").and_then(Value::as_f64).unwrap_or(DEFAULT_WALLPAPER_OPACITY as f64) as f32;
        Some(WallpaperState {
            path: validate_wallpaper_path(p).ok()?,
            opacity: clamp_opacity(op).ok()?,
        })
    });

    Ok(CustomTheme {
        id,
        label,
        description,
        mode,
        light,
        dark,
        font_scale,
        corner_radius,
        wallpaper,
    })
}

fn load_custom_themes() -> Vec<CustomTheme> {
    let dir = themes_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !ext.eq_ignore_ascii_case("json") {
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("active.json")) {
            continue;
        }
        if let Ok(theme) = load_custom_from_file(&path) {
            if seen.insert(theme.id.clone()) {
                out.push(theme);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn load_custom_by_id(id: &str) -> Option<CustomTheme> {
    let slug = validate_slug(id).ok()?;
    if is_builtin(&slug) {
        return None;
    }
    let path = themes_dir().join(format!("{slug}.json"));
    if path.is_file() {
        if let Ok(t) = load_custom_from_file(&path) {
            return Some(t);
        }
    }
    load_custom_themes().into_iter().find(|t| t.id == slug)
}

fn swatch_for(mode: &str, light: &ThemePalette, dark: &ThemePalette) -> [[u8; 3]; 3] {
    let p = if mode == "dark" { dark } else { light };
    [p.bg, p.card, p.primary]
}

fn builtin_summary(b: &BuiltinPreset, active_id: &str) -> ThemeSummary {
    ThemeSummary {
        id: b.id.to_string(),
        label: b.label.to_string(),
        description: b.description().to_string(),
        mode: b.mode.to_string(),
        builtin: true,
        active: b.id == active_id,
        swatches: swatch_for(b.mode, &b.light, &b.dark),
    }
}

fn custom_summary(c: &CustomTheme, active_id: &str) -> ThemeSummary {
    ThemeSummary {
        id: c.id.clone(),
        label: c.label.clone(),
        description: c.description.clone(),
        mode: c.mode.clone(),
        builtin: false,
        active: c.id == active_id,
        swatches: swatch_for(&c.mode, &c.light, &c.dark),
    }
}

fn notify(state: Option<&AppState>) {
    if let Some(st) = state {
        let _ = st.events.send(BusEvent {
            chat_id: None,
            payload: json!({ "event": "theme_changed" }),
        });
    }
}

// ------------------------------------------------------------ public API

/// Lists all built-in presets followed by valid custom themes.
pub fn list_themes() -> Vec<ThemeSummary> {
    let active = read_active();
    let active_id = if has_theme(&active.active) { active.active.as_str() } else { "default" };
    let mut out: Vec<ThemeSummary> = BUILTINS.iter().map(|b| builtin_summary(b, active_id)).collect();
    for c in load_custom_themes() {
        out.push(custom_summary(&c, active_id));
    }
    out
}

/// Returns `true` when `id` matches a built-in preset or a valid custom theme.
pub fn has_theme(id: &str) -> bool {
    let s = id.trim().to_ascii_lowercase();
    is_builtin(&s) || load_custom_by_id(&s).is_some()
}

/// Resolves the currently active theme with fallback to `default`.
pub fn resolved_active() -> ResolvedTheme {
    let active = read_active();
    let mode = active.mode.clone();
    let wallpaper = match &active.wallpaper {
        Some(w) => Some(Some((w.path.clone(), w.opacity))),
        None => active.wallpaper_cleared.then_some(None),
    };
    let active_id = active.active.to_ascii_lowercase();

    if let Some(b) = find_builtin(&active_id) {
        return ResolvedTheme {
            id: b.id.to_string(),
            label: b.label.to_string(),
            is_default: b.id == "default",
            light: b.light,
            dark: b.dark,
            mode: mode.or_else(|| Some(b.mode.to_string())),
            font_scale: active.font_scale,
            corner_radius: clamp_corner_radius(active.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS)),
            wallpaper,
        };
    }

    if let Some(c) = load_custom_by_id(&active_id) {
        // (Its picture and text size went into `active` when it was applied. What
        // the owner has changed since does not come back from its file.)
        return ResolvedTheme {
            id: c.id,
            label: c.label,
            is_default: false,
            light: c.light,
            dark: c.dark,
            mode: mode.or(Some(c.mode)),
            font_scale: active.font_scale,
            corner_radius: clamp_corner_radius(active.corner_radius.or(c.corner_radius).unwrap_or(DEFAULT_CORNER_RADIUS)),
            wallpaper,
        };
    }

    let d = &BUILTINS[0];
    ResolvedTheme {
        id: d.id.to_string(),
        label: d.label.to_string(),
        is_default: true,
        light: d.light,
        dark: d.dark,
        mode: mode.or_else(|| Some(d.mode.to_string())),
        font_scale: active.font_scale,
        corner_radius: clamp_corner_radius(active.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS)),
        wallpaper,
    }
}

/// The background picture is the owner's own from now on: he has chosen, changed
/// or removed it in Settings. No theme takes it away or brings the old one back.
pub fn picture_is_the_owners() {
    the_owner_changed(|active| {
        active.wallpaper = None;
        active.wallpaper_cleared = false;
    });
}

/// The same for the text size.
pub fn text_size_is_the_owners() {
    the_owner_changed(|active| active.font_scale = None);
}

/// `shown` is the picture the app shows when it starts. Until 0.7.2 a change in
/// Settings was not told here: another picture than that one would come back.
pub fn settle_picture(shown: Option<&str>) {
    let theirs = read_active().wallpaper;
    if theirs.is_some_and(|w| !shown.is_some_and(|s| s.eq_ignore_ascii_case(&w.path))) {
        picture_is_the_owners();
    }
}

fn the_owner_changed(change: impl FnOnce(&mut ActiveState)) {
    // Without the file no theme has brought anything.
    if active_path().is_file() {
        let mut active = read_active();
        change(&mut active);
        let _ = write_active(&active);
    }
}

/// Applies a built-in or custom theme by `id` and optional `mode` override.
pub fn apply_theme(state: Option<&AppState>, id: &str, mode: Option<&str>) -> Result<ThemeSummary, String> {
    let target = id.trim().to_ascii_lowercase();
    let mode_override = match mode {
        Some(m) if !m.trim().is_empty() => Some(normalize_mode(m)?),
        _ => None,
    };
    let mut active = read_active();
    // Named again to change one thing, the theme in use keeps the text size and
    // the corners that were asked for beside it.
    let same = active.active.eq_ignore_ascii_case(&target);

    let summary = if let Some(b) = find_builtin(&target) {
        active.active = b.id.to_string();
        active.mode = mode_override.or_else(|| Some(b.mode.to_string()));
        if !same {
            // (One without a text size of its own brings the owner's back, and one
            // without corners the usual ones.)
            active.font_scale = None;
            active.corner_radius = None;
        }
        write_active(&active)?;
        builtin_summary(b, b.id)
    } else if let Some(c) = load_custom_by_id(&target) {
        active.active = c.id.clone();
        active.mode = mode_override.or_else(|| Some(c.mode.clone()));
        if !same {
            active.font_scale = c.font_scale;
            active.corner_radius = c.corner_radius;
        }
        if c.wallpaper.is_some() {
            active.set_wallpaper(c.wallpaper.clone());
        }
        write_active(&active)?;
        custom_summary(&c, &c.id)
    } else {
        return Err(format!("unknown theme '{id}'. Use list to see available themes."));
    };

    notify(state);
    Ok(summary)
}

/// Switches only the color mode (`"light"`, `"dark"`, or `"system"`).
pub fn set_mode(state: Option<&AppState>, mode: &str) -> Result<String, String> {
    let normalized = normalize_mode(mode)?;
    let mut active = read_active();
    active.mode = Some(normalized.clone());
    write_active(&active)?;
    notify(state);
    Ok(normalized)
}

/// Resets theme, mode and corner radius back to PUNI defaults, and takes away a
/// text size and a wallpaper that came with a theme: the app shows the owner's
/// own size again.
pub fn reset(state: Option<&AppState>) -> Result<(), String> {
    let mut old = read_active();
    old.drop_wallpaper();
    write_active(&ActiveState { wallpaper_cleared: old.wallpaper_cleared, ..Default::default() })?;
    notify(state);
    Ok(())
}

/// Deletes a custom theme file. Rejects built-in presets; reverts to `default` if active.
pub fn delete_theme(state: Option<&AppState>, id: &str) -> Result<(), String> {
    let slug = validate_slug(id)?;
    if is_builtin(&slug) {
        return Err(format!("cannot delete built-in theme '{slug}'"));
    }
    let path = themes_dir().join(format!("{slug}.json"));
    if !path.is_file() {
        return Err(format!("custom theme '{slug}' not found"));
    }
    fs::remove_file(&path).map_err(|e| format!("failed to delete '{}': {e}", path.display()))?;

    let mut active = read_active();
    if active.active.eq_ignore_ascii_case(&slug) {
        active.active = default_theme_id();
        active.mode = Some("system".to_string());
        active.font_scale = None;
        active.corner_radius = None;
        active.drop_wallpaper();
        write_active(&active)?;
        notify(state);
    }
    Ok(())
}

// ------------------------------------------------------------ ui_theme tool

/// OpenAI function schema for the `ui_theme` tool.
pub fn tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "ui_theme",
            "description": "Manage PUNI's UI theme presets, custom themes, WCAG AA contrast checks, corner radius, font scale, and wallpaper.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "get", "save", "create", "apply", "delete", "reset"],
                        "description": "Operation to perform. save on a custom theme that exists keeps what the call leaves out."
                    },
                    "id": {
                        "type": "string",
                        "description": "Theme slug ([a-z0-9_-], 1..=48). Required for apply/delete; optional for get (defaults to active) and save (slugified from label if omitted)."
                    },
                    "label": {
                        "type": "string",
                        "description": "Display name for a saved custom theme."
                    },
                    "description": {
                        "type": "string",
                        "description": "Short description of the theme."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["light", "dark", "system"],
                        "description": "Preferred color polarity."
                    },
                    "seeds": {
                        "type": "object",
                        "description": "Seed colors (hex #rgb/#rrggbb/#rrggbbaa): background, foreground, primary, primaryForeground, accent, accentSoft, sidebar, card, bubble, secondary, border, borderStrong, body, mutedForeground, link, success, warning, error. A new theme should name at least background, foreground and primary. On a custom theme that exists these three together make both palettes anew; with fewer, only the colors named here change (primary and accent in both palettes)."
                    },
                    "light_seeds": {
                        "type": "object",
                        "description": "Optional explicit seed colors for the light palette. Alone, they leave the dark one of a theme that exists as it is."
                    },
                    "dark_seeds": {
                        "type": "object",
                        "description": "Optional explicit seed colors for the dark palette. Alone, they leave the light one of a theme that exists as it is."
                    },
                    "font_scale": {
                        "type": "number",
                        "description": "Optional UI font scale multiplier (clamped to 0.80..=1.40). A new theme without one shows the user's own text size; one that is saved or applied again keeps the size it had."
                    },
                    "corner_radius": {
                        "type": "integer",
                        "description": "Optional card/control corner radius in pixels (clamped to 4..=20, default 12). Another theme brings its own or the default."
                    },
                    "wallpaper_path": {
                        "type": "string",
                        "description": "Optional wallpaper image path (relative inside themes dir or absolute path to png/jpg/jpeg/webp/bmp/gif)."
                    },
                    "wallpaper_opacity": {
                        "type": "number",
                        "description": "Optional wallpaper opacity (clamped to 0.03..=0.60, default 0.15)."
                    },
                    "clear_wallpaper": {
                        "type": "boolean",
                        "description": "When true, removes the background picture, also one the user chose in Settings. Only when the user asks for that."
                    },
                    "apply": {
                        "type": "boolean",
                        "description": "For save/create: apply immediately after saving (default true)."
                    }
                },
                "required": ["action"]
            }
        }
    })
}

fn theme_detail_json(
    id: &str,
    label: &str,
    description: &str,
    mode: &str,
    builtin: bool,
    active: bool,
    light: &ThemePalette,
    dark: &ThemePalette,
    font_scale: Option<f32>,
    corner_radius: u8,
    wallpaper: Option<&WallpaperState>,
) -> Value {
    let (light_c, mut warnings) = contrast_report(light, "light");
    let (dark_c, dark_w) = contrast_report(dark, "dark");
    warnings.extend(dark_w);
    json!({
        "id": id,
        "label": label,
        "description": description,
        "mode": mode,
        "builtin": builtin,
        "active": active,
        "font_scale": font_scale,
        "corner_radius": corner_radius,
        "wallpaper": wallpaper.map(|w| json!({ "path": w.path, "opacity": w.opacity })),
        "light": palette_to_hex_json(light),
        "dark": palette_to_hex_json(dark),
        "contrast": {
            "light": light_c,
            "dark": dark_c,
            "warnings": warnings,
        }
    })
}

fn parse_wallpaper_arg(args: &Value) -> Result<Option<Option<WallpaperState>>, String> {
    if args.get("clear_wallpaper").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(Some(None));
    }
    if let Some(raw_path) = args.get("wallpaper_path").and_then(Value::as_str) {
        let path = validate_wallpaper_path(raw_path)?;
        if CAN_SHOW.get().is_some_and(|can_show| !can_show(&path)) {
            return Err(format!("PUNI cannot open this picture as a wallpaper, so nothing was changed: '{path}' (is it damaged, far too large, or another format than its name says?). Convert it to PNG or JPEG, or take another one."));
        }
        let opacity = match args.get("wallpaper_opacity").and_then(Value::as_f64) {
            Some(v) => clamp_opacity(v as f32)?,
            None => DEFAULT_WALLPAPER_OPACITY,
        };
        return Ok(Some(Some(WallpaperState { path, opacity })));
    }
    Ok(None)
}

/// Another opacity without a picture is for the one that is there.
fn set_opacity(args: &Value, picture: &mut Option<WallpaperState>) -> Result<(), String> {
    if let (Some(w), Some(op)) = (picture, args.get("wallpaper_opacity").and_then(Value::as_f64)) {
        w.opacity = clamp_opacity(op as f32)?;
    }
    Ok(())
}

/// Executes the `ui_theme` tool.
pub fn tool(state: &AppState, args: &Value) -> Result<String, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => {
            let active = read_active();
            let themes = list_themes();
            serde_json::to_string_pretty(&json!({
                "active": active.active,
                "mode": active.mode,
                "font_scale": active.font_scale,
                "corner_radius": active.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS),
                "wallpaper": active.wallpaper.map(|w| json!({ "path": w.path, "opacity": w.opacity })),
                "themes": themes,
            }))
            .map_err(|e| e.to_string())
        }
        "get" => {
            let active = read_active();
            let requested = args
                .get("id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| active.active.to_ascii_lowercase());
            let detail = if let Some(b) = find_builtin(&requested) {
                let is_active = active.active.eq_ignore_ascii_case(b.id);
                theme_detail_json(
                    b.id,
                    b.label,
                    b.description(),
                    if is_active { active.mode.as_deref().unwrap_or(b.mode) } else { b.mode },
                    true,
                    is_active,
                    &b.light,
                    &b.dark,
                    if is_active { active.font_scale } else { None },
                    if is_active { active.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS) } else { DEFAULT_CORNER_RADIUS },
                    if is_active { active.wallpaper.as_ref() } else { None },
                )
            } else if let Some(c) = load_custom_by_id(&requested) {
                let is_active = active.active.eq_ignore_ascii_case(&c.id);
                theme_detail_json(
                    &c.id,
                    &c.label,
                    &c.description,
                    if is_active { active.mode.as_deref().unwrap_or(&c.mode) } else { &c.mode },
                    false,
                    is_active,
                    &c.light,
                    &c.dark,
                    // (What is in use: the owner may have set another size, or taken
                    // the picture away, since its file was written.)
                    if is_active { active.font_scale } else { c.font_scale },
                    if is_active {
                        active.corner_radius.or(c.corner_radius).unwrap_or(DEFAULT_CORNER_RADIUS)
                    } else {
                        c.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS)
                    },
                    if is_active { active.wallpaper.as_ref() } else { c.wallpaper.as_ref() },
                )
            } else {
                return Err(format!("unknown theme '{requested}'"));
            };
            serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())
        }
        "save" | "create" => {
            let label_in = args.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let slug = match args.get("id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                Some(raw) => validate_slug(raw)?,
                None => match label_in {
                    Some(lbl) => slugify_label(lbl)?,
                    None => return Err("save requires 'id' or 'label'".to_string()),
                },
            };
            if is_builtin(&slug) {
                return Err(format!("cannot overwrite built-in theme '{slug}'; choose a custom id"));
            }
            // Saved once more, say with better colours, it keeps what the call does
            // not name: in its file, for the day it is chosen again, and on the
            // screen (below).
            let old = load_custom_by_id(&slug);
            let label = label_in.or(old.as_ref().map(|c| c.label.as_str())).unwrap_or(&slug).to_string();
            let description = args.get("description").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let description = description.or(old.as_ref().map(|c| c.description.as_str())).unwrap_or("").to_string();

            let seeds = args.get("seeds").filter(|v| !v.is_null());
            let light_seeds = args.get("light_seeds").or_else(|| args.get("lightSeeds")).filter(|v| !v.is_null());
            let dark_seeds = args.get("dark_seeds").or_else(|| args.get("darkSeeds")).filter(|v| !v.is_null());
            let asked_mode = args.get("mode").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(normalize_mode).transpose()?;
            let (light, dark, inferred_dark) = if let Some(c) = &old {
                // (The one in use may have been switched to light or dark since.)
                let in_use = Some(read_active()).filter(|a| a.active.eq_ignore_ascii_case(&slug)).and_then(|a| a.mode);
                let seen = asked_mode.as_deref().or(in_use.as_deref()).unwrap_or(&c.mode);
                change_pair(c, seen, seeds, light_seeds, dark_seeds)?
            } else if seeds.is_some() || light_seeds.is_some() || dark_seeds.is_some() {
                resolve_pair(seeds, light_seeds, dark_seeds)?
            } else {
                return Err("save requires 'seeds', 'light_seeds', or 'dark_seeds'".to_string());
            };
            let mode = match &asked_mode {
                Some(m) => m.clone(),
                None => match inferred_dark {
                    Some(true) => "dark".to_string(),
                    Some(false) => "light".to_string(),
                    None => old.as_ref().map_or("system", |c| c.mode.as_str()).to_string(),
                },
            };
            let asked_size = match args.get("font_scale").and_then(Value::as_f64) {
                Some(v) => Some(clamp_font_scale(v as f32)?),
                None => None,
            };
            let font_scale = asked_size.or(old.as_ref().and_then(|c| c.font_scale));
            let asked_radius = args
                .get("corner_radius")
                .and_then(Value::as_u64)
                .map(|v| clamp_corner_radius(v.min(u8::MAX as u64) as u8));
            let corner_radius = asked_radius.or(old.as_ref().and_then(|c| c.corner_radius));
            let wp_change = parse_wallpaper_arg(args)?;
            let mut wallpaper = wp_change.clone().unwrap_or_else(|| old.and_then(|c| c.wallpaper));
            if wp_change.is_none() {
                set_opacity(args, &mut wallpaper)?;
            }

            let mut file_json = json!({
                "id": slug,
                "label": label,
                "description": description,
                "mode": mode,
                "light": palette_to_hex_json(&light),
                "dark": palette_to_hex_json(&dark),
            });
            if let Some(fs_val) = font_scale {
                file_json["fontScale"] = json!(fs_val);
            }
            if let Some(r) = corner_radius {
                file_json["cornerRadius"] = json!(r);
            }
            if let Some(w) = &wallpaper {
                file_json["wallpaper"] = json!({ "path": w.path, "opacity": w.opacity });
            }
            let bytes = serde_json::to_vec_pretty(&file_json).map_err(|e| e.to_string())?;
            let path = themes_dir().join(format!("{slug}.json"));
            atomic_write(&path, &bytes)?;

            let do_apply = args.get("apply").and_then(Value::as_bool).unwrap_or(true);
            if do_apply {
                let mut active = read_active();
                let same = active.active.eq_ignore_ascii_case(&slug);
                if asked_size.is_some() || !same {
                    active.font_scale = font_scale;
                }
                if asked_radius.is_some() || !same {
                    active.corner_radius = corner_radius;
                }
                // (Colours that are seen only in light or only in dark ask for that mode.)
                if asked_mode.is_some() || inferred_dark.is_some() || !same {
                    active.mode = Some(mode.clone());
                }
                active.active = slug.clone();
                match wp_change {
                    Some(wc) => active.set_wallpaper(wc),
                    None if same => set_opacity(args, &mut active.wallpaper)?,
                    None if wallpaper.is_some() => active.set_wallpaper(wallpaper.clone()),
                    None => {}
                }
                write_active(&active)?;
                notify(Some(state));
            }

            let mut detail = theme_detail_json(
                &slug,
                &label,
                &description,
                &mode,
                false,
                do_apply,
                &light,
                &dark,
                font_scale,
                corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS),
                wallpaper.as_ref(),
            );
            detail["saved"] = json!(true);
            detail["applied"] = json!(do_apply);
            detail["path"] = json!(crate::workspaces::clean_win_path(&path));
            serde_json::to_string_pretty(&detail).map_err(|e| e.to_string())
        }
        "apply" => {
            let id = args.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let mode = args.get("mode").and_then(Value::as_str);
            let font_scale = match args.get("font_scale").and_then(Value::as_f64) {
                Some(v) => Some(clamp_font_scale(v as f32)?),
                None => None,
            };
            let corner_radius = args
                .get("corner_radius")
                .and_then(Value::as_u64)
                .map(|v| clamp_corner_radius(v.min(u8::MAX as u64) as u8));
            let wp_change = parse_wallpaper_arg(args)?;

            let summary = if let Some(theme_id) = id {
                apply_theme(None, theme_id, mode)?
            } else if let Some(m) = mode.filter(|m| !m.trim().is_empty()) {
                let _ = set_mode(None, m)?;
                list_themes().into_iter().find(|t| t.active).ok_or_else(|| "no active theme".to_string())?
            } else {
                list_themes().into_iter().find(|t| t.active).ok_or_else(|| "no active theme".to_string())?
            };

            let mut active = read_active();
            if let Some(fs_val) = font_scale {
                active.font_scale = Some(fs_val);
            }
            if let Some(r) = corner_radius {
                active.corner_radius = Some(r);
            }
            match wp_change {
                Some(wc) => active.set_wallpaper(wc),
                None => set_opacity(args, &mut active.wallpaper)?,
            }
            write_active(&active)?;
            notify(Some(state));

            serde_json::to_string_pretty(&json!({
                "applied": true,
                "theme": summary,
                "mode": active.mode,
                "font_scale": active.font_scale,
                "corner_radius": active.corner_radius.unwrap_or(DEFAULT_CORNER_RADIUS),
                "wallpaper": active.wallpaper.map(|w| json!({ "path": w.path, "opacity": w.opacity })),
            }))
            .map_err(|e| e.to_string())
        }
        "delete" => {
            let id = args.get("id").and_then(Value::as_str).ok_or_else(|| "delete requires 'id'".to_string())?;
            delete_theme(Some(state), id)?;
            serde_json::to_string_pretty(&json!({ "deleted": id.trim().to_ascii_lowercase() })).map_err(|e| e.to_string())
        }
        "reset" => {
            reset(Some(state))?;
            serde_json::to_string_pretty(&json!({ "reset": true, "active": "default", "mode": "system" })).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown ui_theme action '{other}' (expected list, get, save, apply, delete, reset)")),
    }
}

// ------------------------------------------------------------ slash & agent prompt

fn format_theme_list(themes: &[ThemeSummary]) -> String {
    let mut lines = vec![crate::say!("**Themes**", "**Danh sách giao diện**")];
    for t in themes {
        let mark = if t.active { "•" } else { " " };
        let kind = if t.builtin {
            crate::say!("built-in", "có sẵn")
        } else {
            crate::say!("custom", "tự tạo")
        };
        let active_tag = if t.active {
            crate::say!(" (active)", " (đang dùng)")
        } else {
            String::new()
        };
        lines.push(format!("{mark} `{}` — **{}** [{} · {}]{active_tag}: {}", t.id, t.label, t.mode, kind, t.description));
    }
    lines.push(String::new());
    lines.push(crate::say!(
        "Usage: `/theme <id>`, `/theme light|dark|system`, `/theme reset`, `/theme delete <id>`, or `/theme <describe the look you want>`.",
        "Cách dùng: `/theme <id>`, `/theme sáng|tối|hệ thống`, `/theme mặc định`, `/theme xoá <id>`, hoặc `/theme <mô tả phong cách muốn tạo>`."
    ));
    lines.join("\n")
}

/// Words behind `/theme` that do something at once.
const LIST: &[&str] = &["list", "ls", "ds", "danh sách", "danh sach"];
const RESET: &[&str] = &["reset", "default", "mặc định", "mac dinh"];
const LIGHT: &[&str] = &["light", "sáng", "sang"];
const DARK: &[&str] = &["dark", "tối", "toi"];
const SYSTEM: &[&str] = &["system", "auto", "hệ thống", "he thong", "tự động", "tu dong"];
/// These with a theme behind them.
const USE: &[&str] = &["use", "apply", "dùng", "dung"];
const DELETE: &[&str] = &["delete", "rm", "xoá", "xóa", "xoa"];

fn typed(words: &str) -> String {
    words.nfc().collect::<String>().to_lowercase()
}

/// Whether `/theme <arg>` is a message for the model ([`agent_prompt`]): it has
/// no argument, or one that describes a look. The rest is done at once
/// ([`slash_reply`]).
pub fn is_request(arg: &str) -> bool {
    let word = typed(arg.trim());
    let first = arg.trim().split_once(char::is_whitespace).map(|(cmd, _)| typed(cmd));
    let at_once = [LIST, RESET, LIGHT, DARK, SYSTEM].iter().any(|l| l.contains(&word.as_str())) || first.is_some_and(|f| [USE, DELETE].iter().any(|l| l.contains(&f.as_str())));
    word.is_empty() || !at_once && !has_theme(&word)
}

/// Handles instant `/theme` subcommands. Returns `None` when the argument is empty
/// or free-form text (so `commands.rs` routes it to [`agent_prompt`]).
pub fn slash_reply(state: &AppState, arg: &str) -> Option<String> {
    if is_request(arg) {
        return None;
    }
    let trimmed = arg.trim();
    let lower = typed(trimmed);

    if LIST.contains(&lower.as_str()) {
        return Some(format_theme_list(&list_themes()));
    }
    if RESET.contains(&lower.as_str()) {
        return Some(match reset(Some(state)) {
            Ok(()) => crate::say!("Reset theme to **default** (`system` mode).", "Đã đặt lại giao diện **mặc định** (chế độ `system`)."),
            Err(e) => format!("Error: {e}"),
        });
    }
    if LIGHT.contains(&lower.as_str()) {
        return Some(match set_mode(Some(state), "light") {
            Ok(_) => crate::say!("Switched to **light** mode.", "Đã chuyển sang chế độ **sáng**."),
            Err(e) => format!("Error: {e}"),
        });
    }
    if DARK.contains(&lower.as_str()) {
        return Some(match set_mode(Some(state), "dark") {
            Ok(_) => crate::say!("Switched to **dark** mode.", "Đã chuyển sang chế độ **tối**."),
            Err(e) => format!("Error: {e}"),
        });
    }
    if SYSTEM.contains(&lower.as_str()) {
        return Some(match set_mode(Some(state), "system") {
            Ok(_) => crate::say!("Switched to **system** mode.", "Đã chuyển sang chế độ theo **hệ thống**."),
            Err(e) => format!("Error: {e}"),
        });
    }

    if let Some((cmd, rest)) = trimmed.split_once(char::is_whitespace) {
        let cmd = typed(cmd);
        let target = rest.trim();
        if USE.contains(&cmd.as_str()) && !target.is_empty() {
            return Some(match apply_theme(Some(state), target, None) {
                Ok(s) => crate::say!("Applied theme **{}** (`{}`).", "Đã áp dụng giao diện **{}** (`{}`).", s.label, s.id),
                Err(e) => format!("Error: {e}"),
            });
        }
        if DELETE.contains(&cmd.as_str()) && !target.is_empty() {
            return Some(match delete_theme(Some(state), target) {
                Ok(()) => crate::say!("Deleted custom theme `{target}`.", "Đã xoá giao diện tự tạo `{target}`."),
                Err(e) => format!("Error: {e}"),
            });
        }
    }

    if has_theme(&lower) {
        return Some(match apply_theme(Some(state), &lower, None) {
            Ok(s) => crate::say!("Applied theme **{}** (`{}`).", "Đã áp dụng giao diện **{}** (`{}`).", s.label, s.id),
            Err(e) => format!("Error: {e}"),
        });
    }

    None
}

/// Builds the `[Theme] …` prompt for free-form `/theme` requests.
/// Always starts with `"[Theme] "` so `agent.rs` puts `"ui_theme"` into `must`.
pub fn agent_prompt(request: &str) -> String {
    let resolved = resolved_active();
    let themes = list_themes();
    let list_lines: Vec<String> = themes
        .iter()
        .map(|t| {
            let tag = if t.builtin { "builtin" } else { "custom" };
            let active = if t.active { " [ACTIVE]" } else { "" };
            format!("- `{}` ({}, {}, {tag}){active}: {}", t.id, t.label, t.mode, t.description)
        })
        .collect();
    let wp_line = match resolved.wallpaper.as_ref().and_then(|o| o.as_ref()) {
        Some((p, op)) => format!("{p} (opacity {op:.2})"),
        None => "none".to_string(),
    };
    let req = request.trim();
    if req.is_empty() {
        format!(
            "[Theme] The user ran `/theme` without a description.\n\n\
             Current theme: `{}` ({}), mode: `{}`, corner_radius: {}, font_scale: {:?}, wallpaper: {wp_line}\n\
             Available themes:\n{}\n\n\
             Propose 3–4 distinct visual directions (mixing curated built-in presets and custom ideas tailored to PUNI), briefly showing their mood and key colors, and ask which one they want to apply or customize. Do NOT modify the theme yet. Remind them they can also run `/theme <id>` or `/theme reset` anytime.",
            resolved.id,
            resolved.label,
            resolved.mode.as_deref().unwrap_or("system"),
            resolved.corner_radius,
            resolved.font_scale,
            list_lines.join("\n"),
        )
    } else {
        format!(
            "[Theme] Design and apply a PUNI UI theme for the user's request: {req}\n\n\
             Current theme: `{}` ({}), mode: `{}`, corner_radius: {}, font_scale: {:?}, wallpaper: {wp_line}\n\
             Available themes:\n{}\n\n\
             Workflow:\n\
             1. If the user named an existing preset/custom theme, call `ui_theme(action=\"apply\", id=...)` (plus any requested mode/radius/font/wallpaper options).\n\
             2. Otherwise, design a cohesive WCAG AA palette (`fg/bg >= 4.5:1`, `body/card >= 4.5:1`, `primary_fg/primary >= 3.0:1`, `link/bg >= 3.0:1`) and call `ui_theme(action=\"save\", id=..., label=..., description=..., mode=..., seeds=..., apply=true)` (you may also provide `light_seeds` / `dark_seeds`, `corner_radius`, `font_scale`, `wallpaper_path`, `wallpaper_opacity`).\n\
             3. Check the returned `contrast.warnings`. If any warning exists, immediately call `ui_theme(action=\"save\", ..., apply=true)` again with adjusted colors until there are zero warnings.\n\
             4. Summarize the applied theme ID, mode, key hex colors (bg, card, fg, body, primary, link), and mention `/theme reset` to revert.",
            resolved.id,
            resolved.label,
            resolved.mode.as_deref().unwrap_or("system"),
            resolved.corner_radius,
            resolved.font_scale,
            list_lines.join("\n"),
        )
    }
}
