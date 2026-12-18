//! Uses fonts already installed with Windows instead of embedding them, so the
//! exe stays small while Vietnamese, CJK and symbols still render.
//!
//! The large CJK and Korean fonts (~12 MB each) are only loaded the first time
//! such text appears, which keeps memory low for everyone else.

use eframe::egui::{self, FontData, FontFamily};
use eframe::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use std::sync::atomic::{AtomicBool, Ordering};

static CJK_LOADED: AtomicBool = AtomicBool::new(false);
static HANGUL_LOADED: AtomicBool = AtomicBool::new(false);
static EMOJI_LOADED: AtomicBool = AtomicBool::new(false);

fn fonts_dir() -> std::path::PathBuf {
    std::env::var_os("WINDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "C:\\Windows".into())
        .join("Fonts")
}

/// Fonts installed for the current user only (Settings → Fonts → "Install for me").
fn user_fonts_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("Microsoft").join("Windows").join("Fonts"))
}

/// A font file mapped into memory instead of copied: Windows shares the
/// pages with every program using the font and they are not counted as PUNI's
/// own memory (Segoe UI, its symbols, emoji and the CJK fallbacks are 5 to
/// 30 MB). The mapping lives as long as the process, like the font itself.
/// Falls back to reading the file.
fn font_bytes(path: &std::path::Path) -> Option<&'static [u8]> {
    if let Ok(f) = std::fs::File::open(path) {
        // SAFETY: Windows keeps an installed font file read-only while it is mapped.
        if let Ok(map) = unsafe { memmap2::Mmap::map(&f) } {
            let map: &'static memmap2::Mmap = Box::leak(Box::new(map));
            return Some(&map[..]);
        }
    }
    Some(Box::leak(std::fs::read(path).ok()?.into_boxed_slice()))
}

fn add(ctx: &egui::Context, file: &str, families: &[(FontFamily, FontPriority)]) -> bool {
    let read = |dir: std::path::PathBuf| font_bytes(&dir.join(file));
    let Some(bytes) = read(fonts_dir()).or_else(|| user_fonts_dir().and_then(read)) else { return false };
    // Segoe UI's line box is taller above the capitals than below them, so
    // text centred by its line box sits about a pixel low in buttons, chips
    // and rows. Lifting the glyphs by 6 % of the size puts the capitals and
    // digits on the centre line everywhere at once.
    let lift = file.starts_with("segoeui") || file.starts_with("seguisb");
    let tweak = egui::FontTweak { y_offset_factor: if lift { -0.06 } else { 0.0 }, ..Default::default() };
    ctx.add_font(FontInsert::new(
        file,
        FontData::from_static(bytes).tweak(tweak),
        families
            .iter()
            .map(|(family, priority)| InsertFontFamily { family: family.clone(), priority: *priority })
            .collect(),
    ));
    true
}

/// Fonts from `C:\Windows\Fonts`. egui's bundled fonts are not compiled in
/// (~1.3 MB), so these are the only fonts: text, code, symbols, emoji.
pub fn install(ctx: &egui::Context) {
    use FontFamily::{Monospace, Proportional};
    use FontPriority::{Highest, Lowest};
    let sb = crate::style::sb();
    let display = crate::style::display();
    // Segoe UI for text; it also backs the semibold and display families
    // for glyphs their own faces lack.
    if !add(ctx, "segoeui.ttf", &[(Proportional, Highest), (sb.clone(), Lowest), (display.clone(), Lowest)]) {
        add(ctx, "arial.ttf", &[(Proportional, Highest), (sb.clone(), Lowest), (display.clone(), Lowest)]);
    }
    // Titles, labels and the selected row: egui has no bold, so a real
    // semibold face is a family of its own.
    // The display family (greeting, page titles) uses the same face.
    if !add(ctx, "seguisb.ttf", &[(sb.clone(), Highest), (display.clone(), Highest)]) {
        add(ctx, "segoeuib.ttf", &[(sb.clone(), Highest), (display.clone(), Highest)]);
    }
    // Cascadia Mono (Windows 11, Windows Terminal), else Consolas.
    if !add(ctx, "CascadiaMono.ttf", &[(Monospace, Highest)]) && !add(ctx, "consola.ttf", &[(Monospace, Highest)]) {
        add(ctx, "cour.ttf", &[(Monospace, Highest)]);
    }
    // DM Sans, when it is installed (static or variable
    // files), in front of Segoe UI, which stays the fallback for any glyph.
    let dm_regular = ["DMSans-Regular.ttf", "DMSans[opsz,wght].ttf", "DMSans-VariableFont_opsz,wght.ttf"];
    if dm_regular.iter().any(|f| add(ctx, f, &[(Proportional, Highest)])) {
        let _ = ["DMSans-SemiBold.ttf", "DMSans-Medium.ttf"].iter().any(|f| add(ctx, f, &[(sb.clone(), Highest), (display.clone(), Highest)]));
    }
    // The icon font (Phosphor, compiled in): a family of its own, `icons`.
    ctx.add_font(FontInsert::new(
        "phosphor",
        FontData::from_static(include_bytes!("../../../assets/fonts/Phosphor.ttf")),
        vec![InsertFontFamily { family: crate::icons::family(), priority: Highest }],
    ));
    add(ctx, "seguisym.ttf", &[(Proportional, Lowest), (Monospace, Lowest), (sb, Lowest), (display, Lowest)]);
}

/// Pictographs beyond what Segoe UI Symbol covers (e.g. 🧩) come from Segoe
/// UI Emoji, loaded the first time such a character shows up.
fn is_emoji(c: char) -> bool {
    (c as u32) >= 0x1F000
}

fn is_hangul(c: char) -> bool {
    matches!(c as u32, 0xAC00..=0xD7AF | 0x1100..=0x11FF | 0x3130..=0x318F)
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x30FF      // CJK punctuation, hiragana, katakana
        | 0x3400..=0x4DBF    // CJK extension A
        | 0x4E00..=0x9FFF    // CJK unified ideographs
        | 0xF900..=0xFAFF    // compatibility ideographs
        | 0xFF00..=0xFFEF)   // full-width forms
}

/// Loads the CJK or Korean fallback font the first time `text` needs it.
pub fn ensure_for(ctx: &egui::Context, text: &str) {
    use FontFamily::{Monospace, Proportional};
    use FontPriority::Lowest;
    let sb = crate::style::sb();
    let fams = [(Proportional, Lowest), (Monospace, Lowest), (sb, Lowest), (crate::style::display(), Lowest)];
    let need_cjk = !CJK_LOADED.load(Ordering::Relaxed) && text.chars().any(is_cjk);
    let need_hangul = !HANGUL_LOADED.load(Ordering::Relaxed) && text.chars().any(is_hangul);
    if !EMOJI_LOADED.load(Ordering::Relaxed) && text.chars().any(is_emoji) && !EMOJI_LOADED.swap(true, Ordering::Relaxed) {
        add(ctx, "seguiemj.ttf", &fams);
    }
    if need_cjk && !CJK_LOADED.swap(true, Ordering::Relaxed) {
        // Microsoft YaHei Light, falling back to SimSun on older systems.
        if !add(ctx, "msyhl.ttc", &fams) {
            add(ctx, "simsun.ttc", &fams);
        }
    }
    if need_hangul && !HANGUL_LOADED.swap(true, Ordering::Relaxed) {
        add(ctx, "malgun.ttf", &fams);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_scripts_that_need_extra_fonts() {
        assert!("你好".chars().any(is_cjk));
        assert!("カタカナ".chars().any(is_cjk));
        assert!("안녕".chars().any(is_hangul));
        assert!(!"Tiếng Việt có dấu: ắ ằ ẳ ẵ ặ đ".chars().any(|c| is_cjk(c) || is_hangul(c)));
        assert!("🧩".chars().any(is_emoji));
        assert!(!"⚙ ✓ ☾ Tiếng Việt".chars().any(is_emoji));
    }
}
