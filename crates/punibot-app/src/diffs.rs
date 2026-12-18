//! Unified diffs drawn the way code review tools draw them (Codex, OpenCode,
//! Zed): a tinted row per line, a line-number gutter, a thin bar on changed
//! lines and a quiet gap between hunks. The code keeps the body colour.
//!
//! The diff is parsed again every frame: rows borrow the text, so it costs
//! one `Vec` and well under a millisecond for 500 lines, and nothing is left
//! behind in egui's memory.

use crate::style;
use eframe::egui::{self, Color32, FontFamily, FontId, Rect, Sense};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Added,
    Removed,
    Context,
    /// Between hunks; its text is empty, the next file's name, or a line
    /// that is not part of the diff (such as "… (diff truncated)").
    Gap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    pub kind: Kind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    /// The line without its leading sign.
    pub text: &'a str,
}

impl Row<'_> {
    /// The number shown in the gutter: the old one for removed lines.
    pub fn number(&self) -> Option<u32> {
        match self.kind {
            Kind::Removed => self.old,
            _ => self.new,
        }
    }
}

/// Git's header lines that say nothing worth a row.
const META: [&str; 12] = [
    "diff ",
    "index ",
    "new file mode",
    "deleted file mode",
    "old mode",
    "new mode",
    "similarity index",
    "dissimilarity index",
    "rename from",
    "rename to",
    "copy from",
    "copy to",
];

/// Reads a unified diff into rows. File headers and `@@` lines become no
/// rows of their own (a gap between hunks instead); without any header the
/// lines are numbered from 1.
pub fn parse(diff: &str) -> Vec<Row<'_>> {
    let mut lines: Vec<&str> = diff.lines().collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let mut rows = Vec::with_capacity(lines.len());
    let (mut old, mut new) = (1u32, 1u32);
    // Lines still owed to a hunk whose header gave counts.
    let mut left: Option<(u32, u32)> = None;
    let mut in_hunk = false;
    // The file named by the last header, shown in the next gap.
    let mut file: Option<&str> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let owed = matches!(left, Some((a, b)) if a > 0 || b > 0);
        if let Some(rest) = line.strip_prefix("@@") {
            let header = hunk_header(rest);
            if !rows.is_empty() {
                // No gap when the next hunk goes on where the last one ended.
                let joins = file.is_none() && header.is_some_and(|((a, _), (c, _))| a == old && c == new);
                if !joins {
                    rows.push(Row { kind: Kind::Gap, old: None, new: None, text: file.unwrap_or("") });
                }
            }
            file = None;
            if let Some(((a, b), (c, d))) = header {
                (old, new) = (a, c);
                left = if b.is_none() && d.is_none() { None } else { Some((b.unwrap_or(1), d.unwrap_or(1))) };
            } else {
                left = None;
            }
            in_hunk = true;
            continue;
        }
        // `--- a/x` then `+++ b/x`, unless the hunk still owes lines.
        if !owed && line.starts_with("--- ") && lines.get(i).is_some_and(|n| n.starts_with("+++ ")) {
            file = Some(file_name(line, lines[i]));
            i += 1;
            (old, new, left, in_hunk) = (1, 1, None, false);
            continue;
        }
        let (kind, text) = match line.as_bytes().first() {
            Some(b'+') => (Kind::Added, &line[1..]),
            Some(b'-') => (Kind::Removed, &line[1..]),
            Some(b' ') => (Kind::Context, &line[1..]),
            // "\ No newline at end of file"
            Some(b'\\') => continue,
            // A context line whose space an editor stripped.
            None if in_hunk && (left.is_none() || owed) => (Kind::Context, ""),
            None => continue,
            Some(_) => {
                if !META.iter().any(|m| line.starts_with(m)) {
                    rows.push(Row { kind: Kind::Gap, old: None, new: None, text: line });
                }
                continue;
            }
        };
        let row = match kind {
            Kind::Added => Row { kind, old: None, new: Some(new), text },
            Kind::Removed => Row { kind, old: Some(old), new: None, text },
            _ => Row { kind, old: Some(old), new: Some(new), text },
        };
        if kind != Kind::Added {
            old += 1;
        }
        if kind != Kind::Removed {
            new += 1;
        }
        if let Some((a, b)) = &mut left {
            if kind != Kind::Added {
                *a = a.saturating_sub(1);
            }
            if kind != Kind::Removed {
                *b = b.saturating_sub(1);
            }
        }
        in_hunk = true;
        rows.push(row);
    }
    rows
}

/// A hunk's start line and, when given, its count.
type Span = (u32, Option<u32>);

/// `-a,b +c,d @@ …` (after the first `@@`) as ((a, b), (c, d)); a count
/// that is left out is `None`. `None` when either start is missing.
fn hunk_header(rest: &str) -> Option<(Span, Span)> {
    let range = |s: &str| -> Option<Span> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, Some(b.parse().ok()?))),
            None => Some((s.parse().ok()?, None)),
        }
    };
    let (mut old, mut new) = (None, None);
    for tok in rest.split_whitespace() {
        if tok.starts_with("@@") {
            break;
        }
        if let Some(r) = tok.strip_prefix('-') {
            old = old.or_else(|| range(r));
        } else if let Some(r) = tok.strip_prefix('+') {
            new = new.or_else(|| range(r));
        }
    }
    Some((old?, new?))
}

/// The path of a `---`/`+++` header pair, without `a/`/`b/` or a timestamp.
fn file_name<'a>(minus: &'a str, plus: &'a str) -> &'a str {
    let name = |l: &'a str| {
        let n = l[4..].split('\t').next().unwrap_or("").trim();
        n.strip_prefix("b/").or_else(|| n.strip_prefix("a/")).unwrap_or(n)
    };
    match name(plus) {
        "/dev/null" => name(minus),
        n => n,
    }
}

/// Monospace cells a line takes: a tab is 4 (as epaint lays it out), wide
/// scripts and emoji 2. Errs on the wide side.
fn cells(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            '\t' => 4,
            c if c >= '\u{2E80}' => 2,
            _ => 1,
        })
        .sum()
}

struct Tints {
    add: Color32,
    del: Color32,
    add_bar: Color32,
    del_bar: Color32,
    /// The gutter cell of a changed row (light theme only).
    add_gutter: Option<Color32>,
    del_gutter: Option<Color32>,
}

fn tints(dark: bool) -> Tints {
    if dark {
        Tints {
            add: Color32::from_rgb(0x21, 0x3A, 0x2B),
            del: Color32::from_rgb(0x4A, 0x22, 0x1D),
            add_bar: Color32::from_rgb(0x3F, 0xB9, 0x50),
            del_bar: Color32::from_rgb(0xF8, 0x51, 0x49),
            add_gutter: None,
            del_gutter: None,
        }
    } else {
        Tints {
            add: Color32::from_rgb(0xDA, 0xFB, 0xE1),
            del: Color32::from_rgb(0xFF, 0xEB, 0xE9),
            add_bar: Color32::from_rgb(0x2D, 0xA4, 0x4E),
            del_bar: Color32::from_rgb(0xCF, 0x22, 0x2E),
            add_gutter: Some(Color32::from_rgb(0xAC, 0xEE, 0xBB)),
            del_gutter: Some(Color32::from_rgb(0xFF, 0xCE, 0xCB)),
        }
    }
}

const ROW_H: f32 = 20.0;
/// Room between the gutter and the code.
const CODE_PAD: f32 = 10.0;

/// A unified diff as a code review shows it, in a scroll area at most 320 px
/// tall; long lines scroll sideways and the gutter stays in view.
pub fn diff_view(ui: &mut egui::Ui, diff: &str) {
    let rows = parse(diff);
    if rows.is_empty() {
        return;
    }
    let p = *style::palette(ui);
    let t = tints(ui.visuals().dark_mode);
    let num_font = FontId::new(11.5, FontFamily::Monospace);
    let code_font = FontId::new(12.5, FontFamily::Monospace);
    let (num_w, code_w) = ui.ctx().fonts_mut(|f| (f.glyph_width(&num_font, '0'), f.glyph_width(&code_font, '0')));
    let biggest = rows.iter().filter_map(Row::number).max().unwrap_or(1);
    let digits = biggest.checked_ilog10().unwrap_or(0) + 1;
    let gutter = digits as f32 * num_w + 8.0;
    let longest = rows.iter().map(|r| cells(r.text)).max().unwrap_or(0);
    let content_w = gutter + CODE_PAD + longest as f32 * code_w + 16.0;

    egui::ScrollArea::both().id_salt("diff-scroll").max_height(320.0).auto_shrink([false, true]).show(ui, |ui| {
        let width = ui.available_width().max(content_w);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, rows.len() as f32 * ROW_H), Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let clip = ui.clip_rect();
        // Only the rows in view are painted.
        let first = ((clip.top() - rect.top()) / ROW_H).floor().max(0.0) as usize;
        let last = (((clip.bottom() - rect.top()) / ROW_H).ceil().max(0.0) as usize).min(rows.len());
        // The gutter sticks to the left edge when scrolled sideways; the code
        // slides under it.
        let gx = rect.left().max(clip.left());
        let painter = ui.painter();
        let code_painter = painter.with_clip_rect(Rect::from_min_max(egui::pos2(gx + gutter, clip.top()), clip.max));
        for (i, row) in rows.iter().enumerate().take(last).skip(first) {
            let y = rect.top() + i as f32 * ROW_H;
            let line = Rect::from_min_size(egui::pos2(rect.left(), y), egui::vec2(width, ROW_H));
            let cell = Rect::from_min_size(egui::pos2(gx, y), egui::vec2(gutter, ROW_H));
            match row.kind {
                Kind::Added | Kind::Removed => {
                    let added = row.kind == Kind::Added;
                    painter.rect_filled(line, 0.0, if added { t.add } else { t.del });
                    if let Some(c) = if added { t.add_gutter } else { t.del_gutter } {
                        painter.rect_filled(cell, 0.0, c);
                    }
                    let bar = Rect::from_min_size(cell.min, egui::vec2(2.0, ROW_H));
                    painter.rect_filled(bar, 0.0, if added { t.add_bar } else { t.del_bar });
                }
                Kind::Gap => {
                    painter.rect_filled(line, 0.0, p.secondary);
                    // "⋮", drawn as dots so it does not depend on the font.
                    let c = cell.center();
                    for dy in [-4.0, 0.0, 4.0] {
                        painter.circle_filled(egui::pos2(c.x, c.y + dy), 1.1, p.muted_fg);
                    }
                }
                Kind::Context => {}
            }
            if let Some(n) = row.number() {
                let g = painter.layout_no_wrap(n.to_string(), num_font.clone(), p.muted_fg);
                let pos = egui::pos2(cell.right() - 4.0 - g.size().x, y + (ROW_H - g.size().y) / 2.0);
                painter.galley(pos, g, p.muted_fg);
            }
            if !row.text.is_empty() {
                let color = if row.kind == Kind::Gap { p.muted_fg } else { p.body };
                let g = code_painter.layout_no_wrap(row.text.to_owned(), code_font.clone(), color);
                let pos = egui::pos2(rect.left() + gutter + CODE_PAD, y + (ROW_H - g.size().y) / 2.0);
                code_painter.galley(pos, g, color);
            }
        }
    });
}

/// "+12" and "−3" (a real minus sign) for a diff's counts.
pub fn diff_stat(added: usize, removed: usize) -> (String, String) {
    (format!("+{added}"), format!("\u{2212}{removed}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (kind, old, new, text) of every row.
    fn rows(diff: &str) -> Vec<(Kind, Option<u32>, Option<u32>, &str)> {
        parse(diff).into_iter().map(|r| (r.kind, r.old, r.new, r.text)).collect()
    }

    use Kind::{Added as A, Context as C, Gap as G, Removed as R};

    #[test]
    fn numbers_across_two_hunks() {
        let diff = "--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,3 +1,4 @@ fn main() {\n a\n-b\n+B\n+C\n c\n@@ -10,2 +11,2 @@\n j\n-k\n+K\n";
        assert_eq!(
            rows(diff),
            vec![
                (C, Some(1), Some(1), "a"),
                (R, Some(2), None, "b"),
                (A, None, Some(2), "B"),
                (A, None, Some(3), "C"),
                (C, Some(3), Some(4), "c"),
                (G, None, None, ""),
                (C, Some(10), Some(11), "j"),
                (R, Some(11), None, "k"),
                (A, None, Some(12), "K"),
            ]
        );
        assert_eq!(parse(diff)[2].number(), Some(2));
        assert_eq!(parse(diff)[1].number(), Some(2));
    }

    #[test]
    fn header_without_counts() {
        let diff = "@@ -12 +12 @@\n-x\n+y\n@@ -40 +40 @@\n-p\n+q\n";
        assert_eq!(
            rows(diff),
            vec![(R, Some(12), None, "x"), (A, None, Some(12), "y"), (G, None, None, ""), (R, Some(40), None, "p"), (A, None, Some(40), "q")]
        );
    }

    #[test]
    fn no_header_numbers_from_one() {
        assert_eq!(
            rows(" a\n-b\n+c\n d"),
            vec![(C, Some(1), Some(1), "a"), (R, Some(2), None, "b"), (A, None, Some(2), "c"), (C, Some(3), Some(3), "d")]
        );
    }

    #[test]
    fn no_newline_marker_is_ignored() {
        let diff = "@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n";
        assert_eq!(rows(diff), vec![(R, Some(1), None, "a"), (A, None, Some(1), "b")]);
    }

    #[test]
    fn notes_files_and_stripped_context() {
        // PUNI's own diffs end in a note when cut; git headers vanish; a
        // second file's name goes in the gap; an empty line is context.
        let diff = "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n\n-b\n+c\ndiff --git a/y b/y\n--- a/y\n+++ /dev/null\n@@ -1 +0,0 @@\n--- old\n… (diff truncated)\n";
        assert_eq!(
            rows(diff),
            vec![
                (C, Some(1), Some(1), "a"),
                (C, Some(2), Some(2), ""),
                (R, Some(3), None, "b"),
                (A, None, Some(3), "c"),
                (G, None, None, "y"),
                (R, Some(1), None, "-- old"),
                (G, None, None, "… (diff truncated)"),
            ]
        );
    }

    #[test]
    fn hunk_that_goes_on_needs_no_gap() {
        let diff = "@@ -1,1 +1,1 @@\n-a\n+b\n@@ -2,1 +2,1 @@\n c\n";
        assert!(rows(diff).iter().all(|r| r.0 != G));
    }

    #[test]
    fn stat_strings() {
        assert_eq!(diff_stat(12, 3), ("+12".to_string(), "\u{2212}3".to_string()));
    }
}
