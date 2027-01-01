//! Finding the text an edit means to replace (`edit_file`, `apply_patch`).
//!
//! Models copy `old_text` almost right: other line endings, lost trailing
//! spaces, ASCII quotes for typographic ones, accents in one piece where the
//! file has them in two, shifted indentation, `\n` written out, line numbers
//! left in, or one context line remembered wrong.
//! [`locate`] tries ever looser readings, each only when the stricter ones
//! found nothing. Two rules keep the loose ones safe:
//!
//! - the *change* is applied, not the text: lines `old_text` and `new_text`
//!   have in common keep the file's own version, so a context line the model
//!   remembered wrong is not "corrected" to its memory;
//! - lines that are removed or replaced have to match.
//!
//! When nothing fits, [`explain_miss`] shows the closest place in the file
//! and which lines differ, so the next try needs no extra read.

use std::borrow::Cow;
use unicode_normalization::{char::canonical_combining_class, UnicodeNormalization};

use super::text_file;

/// How the text was found, from strict to loose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Exact,
    LineEndings,
    Punctuation,
    /// A letter and its accent are two characters on one side, in the file
    /// (macOS) or in what was sent.
    Accents,
    TrailingSpace,
    Indentation,
    Spacing,
    /// Blank lines are where the file has them, not where `old_text` had them.
    BlankLines,
    /// `old_text` had `\n`, `\"` … written out.
    Escapes,
    /// Only the changed lines and the lines around them match.
    Hunks,
}

impl How {
    /// What to tell the model when the match was not literal.
    pub fn note(self) -> Option<&'static str> {
        Some(match self {
            How::Exact | How::LineEndings => return None,
            How::Punctuation => "matched with typographic quotes or dashes; the file keeps its own in unchanged text",
            How::Accents => "matched with accents that are characters of their own on one side only; the file keeps its own in unchanged text",
            How::TrailingSpace => "matched ignoring trailing spaces",
            How::Indentation => "matched with different indentation; new_text was re-indented to fit the file",
            How::Spacing => "matched ignoring spacing inside lines",
            How::BlankLines => "matched ignoring blank lines; the file keeps its own",
            How::Escapes => "old_text had written-out escapes (\\n, \\\"); they were read as the real characters",
            How::Hunks => "some context lines in old_text differ from the file; only your changed lines were applied and the file's own context was kept",
        })
    }

    /// What was written may differ from `new_text`, so it is worth a look.
    pub fn rewrites(self) -> bool {
        matches!(self, How::Indentation | How::Spacing | How::BlankLines | How::Escapes | How::Hunks)
    }
}

/// One place where the edit fits: the pieces to replace (byte ranges of the
/// file text, in order) and what to put there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub edits: Vec<(usize, usize, String)>,
    /// 1-based first and last line of the matched text.
    pub first_line: usize,
    pub last_line: usize,
}

#[derive(Debug, Clone)]
pub struct Located {
    pub how: How,
    pub places: Vec<Place>,
}

struct Line<'a> {
    start: usize,
    /// End without the line break.
    end: usize,
    /// Start of the next line.
    next: usize,
    text: &'a str,
}

fn lines_of(hay: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut start = 0;
    for piece in hay.split_inclusive('\n') {
        let next = start + piece.len();
        let text = piece.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t)).unwrap_or(piece);
        out.push(Line { start, end: start + text.len(), next, text });
        start = next;
    }
    out
}

fn needle_lines(s: &str) -> Vec<&str> {
    s.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

pub fn line_of(hay: &str, byte: usize) -> usize {
    hay.as_bytes()[..byte.min(hay.len())].iter().filter(|b| **b == b'\n').count() + 1
}

/// [`line_of`] for many places of one text: a word may stand in every line of
/// a table.
struct LineNumbers(Vec<usize>);

impl LineNumbers {
    fn of(text: &str) -> Self {
        Self(text.bytes().enumerate().filter(|(_, b)| *b == b'\n').map(|(i, _)| i).collect())
    }

    fn at(&self, byte: usize) -> usize {
        self.0.partition_point(|b| *b < byte) + 1
    }
}

/// The line break a text mostly uses.
pub fn line_break(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count() - crlf;
    if crlf > 0 && crlf >= lf {
        "\r\n"
    } else {
        "\n"
    }
}

/// `text` with its line breaks written as `eol`.
pub fn with_line_breaks(text: &str, eol: &str) -> String {
    let lf = text.replace("\r\n", "\n");
    if eol == "\r\n" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

/// Typographic characters models type as ASCII (one character for one).
fn plain_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        c => c,
    }
}

/// Belongs to the letter in front of it: an accent, or the rest of a Korean
/// syllable.
fn joins(c: char) -> bool {
    canonical_combining_class(c) != 0 || matches!(c, '\u{1161}'..='\u{1175}' | '\u{11A8}'..='\u{11C2}')
}

/// A line as it is compared: plain punctuation, every accent in one piece with
/// its letter.
fn plain(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(crate::workspaces::composed(s).chars().map(plain_char).collect())
    }
}

/// How the characters of two texts are compared.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Alike {
    Same,
    /// With plain punctuation.
    Plain,
    /// And with every accent in one piece with its letter.
    Composed,
}

/// `text` with LF line breaks, as `alike` compares it, plus for every byte of
/// the result where its character (with the accents behind it) begins and ends
/// in `text`.
fn normalized(text: &str, alike: Alike) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\r' && matches!(chars.peek(), Some((_, '\n'))) {
            continue;
        }
        let mut end = i + c.len_utf8();
        while alike == Alike::Composed {
            let Some((at, mark)) = chars.next_if(|(_, n)| joins(*n)) else { break };
            end = at + mark.len_utf8();
        }
        let from = out.len();
        if end > i + c.len_utf8() {
            out.extend(text[i..end].nfc().map(plain_char));
        } else {
            out.push(if alike == Alike::Same { c } else { plain_char(c) });
        }
        map.resize(map.len() + out.len() - from, (i, end));
    }
    map.push((text.len(), text.len()));
    (out, map)
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.char_indices().zip(b.chars()).find(|((_, x), y)| x != y).map(|((i, _), _)| i).unwrap_or_else(|| a.len().min(b.len()))
}

fn common_suffix(a: &str, b: &str) -> usize {
    let mut n = 0;
    for (x, y) in a.chars().rev().zip(b.chars().rev()) {
        if x != y {
            break;
        }
        n += x.len_utf8();
    }
    n
}

/// Substring search that ignores the kind of line break and what else `alike`
/// says. Text `old` and `new` share at either end is left as the file has it.
fn find_normalized(hay: &str, old: &str, new: &str, alike: Alike, eol: &str) -> Vec<Place> {
    let (h, map) = normalized(hay, alike);
    let (needle, of_needle) = normalized(old, alike);
    if needle.is_empty() {
        return Vec::new();
    }
    let (compare, of_new) = normalized(new, alike);
    // Between two characters of a text, not inside one with its accents.
    let between = |map: &[(usize, usize)], at: usize| at == 0 || map[at].0 != map[at - 1].0;
    // The shared ends, measured on texts where both sides are normalized alike.
    let mut pre = common_prefix(&needle, &compare);
    while !(between(&of_needle, pre) && between(&of_new, pre)) {
        pre -= 1;
    }
    let mut suf = common_suffix(&needle[pre..], &compare[pre..]);
    while !(between(&of_needle, needle.len() - suf) && between(&of_new, compare.len() - suf)) {
        suf -= 1;
    }
    let to = compare.len() - suf;
    let middle = if to > pre { with_line_breaks(&new[of_new[pre].0..of_new[to - 1].1], eol) } else { String::new() };
    let mut numbers: Option<LineNumbers> = None;
    h.match_indices(&needle)
        .map(|(a, m)| (a, a + m.len()))
        .filter(|(a, b)| between(&map, *a) && between(&map, *b) && !hay[map[*b].0..].starts_with(joins))
        .map(|(a, b)| {
            let char_end = |pos: usize| if pos == 0 { map[0].0 } else { map[pos - 1].1 };
            // A break at the edge takes its CR along.
            let edge = |at: usize| if hay.as_bytes().get(at) == Some(&b'\n') && at > 0 && hay.as_bytes()[at - 1] == b'\r' { at - 1 } else { at };
            let (from, to) = (a + pre, b - suf);
            let start = edge(map[from].0);
            let end = if to > from { char_end(to) } else { start };
            let (first, last) = (edge(map[a].0), char_end(b));
            let n = numbers.get_or_insert_with(|| LineNumbers::of(hay));
            Place { edits: vec![(start, end.max(start), middle.clone())], first_line: n.at(first), last_line: n.at(last.saturating_sub(1)) }
        })
        .collect()
}

// --------------------------------------------------------------- line diff

/// So many lines of one text times those of the other are compared.
pub const MOST_PAIRS: usize = 4_000_000;

/// `(op, line)`: ' ' in both, '-' only in `a`, '+' only in `b`; removals first.
/// With more than [`MOST_PAIRS`] between the first and the last change all of that
/// is taken out and put in.
pub fn line_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(char, &'a str)> {
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut ops: Vec<(char, &str)> = a[..pre].iter().map(|l| (' ', *l)).collect();
    if am.len() * bm.len() <= MOST_PAIRS {
        let (n, m) = (am.len(), bm.len());
        let mut lcs = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * (m + 1) + j] = if am[i] == bm[j] { lcs[(i + 1) * (m + 1) + j + 1] + 1 } else { lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                ops.push((' ', am[i]));
                i += 1;
                j += 1;
            } else if i < n && (j == m || lcs[(i + 1) * (m + 1) + j] >= lcs[i * (m + 1) + j + 1]) {
                ops.push(('-', am[i]));
                i += 1;
            } else {
                ops.push(('+', bm[j]));
                j += 1;
            }
        }
    } else {
        ops.extend(am.iter().map(|l| ('-', *l)));
        ops.extend(bm.iter().map(|l| ('+', *l)));
    }
    ops.extend(a[a.len() - suf..].iter().map(|l| (' ', *l)));
    ops
}

/// How far the lines a change left alone have moved: "the lines from 13 on
/// moved by +3, from 41 on by +5", counted as before the change. `None` when
/// they are where they were.
pub fn moved(old: &str, new: &str) -> Option<String> {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let (mut before, mut after, mut by) = (0i64, 0i64, 0i64);
    let mut steps: Vec<(i64, i64)> = Vec::new();
    for (op, _) in line_ops(&a, &b) {
        if op == ' ' && after - before != by {
            by = after - before;
            steps.push((before + 1, by));
        }
        before += i64::from(op != '+');
        after += i64::from(op != '-');
    }
    let told: Vec<String> = steps.iter().take(6).map(|(line, by)| format!("from {line} on {}", if *by == 0 { "stay".into() } else { format!("moved by {by:+}") })).collect();
    let more = if steps.len() > 6 { ", and so on" } else { "" };
    (!told.is_empty()).then(|| format!("the lines {}{more}", told.join(", ")))
}

/// Lines `from` to `to` of a text the way `read_file` shows them, with two more
/// around them and at most 30 in all.
pub fn numbered(text: &str, from: usize, to: usize) -> String {
    const MOST: usize = 30;
    let all: Vec<&str> = text.lines().collect();
    let (first, last) = (from.saturating_sub(2).max(1), (to.max(from) + 2).min(all.len()));
    let row = |n: usize| format!("{n}| {}", clip(all[n - 1], 240));
    if last < first {
        return String::new();
    }
    if last - first < MOST {
        return (first..=last).map(row).collect::<Vec<_>>().join("\n");
    }
    let (head, tail) = (first + MOST * 2 / 3, last + 2 - MOST / 3);
    let rows: Vec<String> = (first..head).map(row).chain(std::iter::once(format!("… lines {head}-{} …", tail - 1))).chain((tail..=last).map(row)).collect();
    rows.join("\n")
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() > max { format!("{}…", s.chars().take(max).collect::<String>()) } else { s.to_string() }
}

// -------------------------------------------------------------- indentation

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

fn width(indent: &str) -> usize {
    indent.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// How the file's indentation relates to the one in `old_text`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shift {
    Same,
    Add(String),
    Remove(String),
    /// Another unit: `want` columns per level became the string `have`.
    Units { want: usize, have: String },
    /// Every depth of `old_text` with the one the file has for it, the
    /// shallowest first.
    Map(Vec<(String, String)>),
}

impl Shift {
    /// The one shift that explains every `(indent in old_text, indent in the file)`.
    fn find(pairs: &[(&str, &str)]) -> Option<Shift> {
        if pairs.iter().all(|(w, h)| w == h) {
            return Some(Shift::Same);
        }
        let (w0, h0) = pairs.first()?;
        if let Some(add) = h0.strip_suffix(*w0) {
            if !add.is_empty() && pairs.iter().all(|(w, h)| h.strip_prefix(add) == Some(*w)) {
                return Some(Shift::Add(add.to_string()));
            }
        }
        if let Some(cut) = w0.strip_suffix(*h0) {
            if !cut.is_empty() && pairs.iter().all(|(w, h)| w.strip_prefix(cut) == Some(*h)) {
                return Some(Shift::Remove(cut.to_string()));
            }
        }
        // Tabs for spaces, or 4 columns for 2.
        let want = pairs.iter().map(|(w, _)| width(w)).filter(|n| *n > 0).min()?;
        let have = pairs.iter().filter(|(w, _)| width(w) == want).map(|(_, h)| h.to_string()).next()?;
        if have.is_empty() {
            return None;
        }
        let fits = pairs.iter().all(|(w, h)| width(w) % want == 0 && *h == have.repeat(width(w) / want));
        fits.then_some(Shift::Units { want, have })
    }

    /// Uneven indentation: each depth in `old_text` stands for one depth in the
    /// file, and what is deeper there is deeper here.
    fn map(pairs: &[(&str, &str)]) -> Option<Shift> {
        let mut depths: Vec<(String, String)> = Vec::new();
        for (want, have) in pairs {
            match depths.iter().find(|d| d.0 == *want) {
                Some(d) if d.1 != *have => return None,
                Some(_) => {}
                None => depths.push((want.to_string(), have.to_string())),
            }
        }
        depths.sort_by_key(|d| width(&d.0));
        let in_order = depths.windows(2).all(|d| width(&d[0].0) < width(&d[1].0) && width(&d[0].1) < width(&d[1].1));
        in_order.then_some(Shift::Map(depths))
    }

    fn apply(&self, line: &str) -> String {
        if line.trim().is_empty() {
            return line.to_string();
        }
        let ind = indent_of(line);
        let body = &line[ind.len()..];
        match self {
            Shift::Same => line.to_string(),
            Shift::Add(add) => format!("{add}{line}"),
            Shift::Remove(cut) => line.strip_prefix(cut.as_str()).map(str::to_string).unwrap_or_else(|| body.to_string()),
            Shift::Units { want, have } => {
                let w = width(ind);
                format!("{}{}{body}", have.repeat(w / want), " ".repeat(w % want))
            }
            // A depth that is new: the nearest known one around it, and the rest.
            Shift::Map(depths) => match depths.iter().rev().find_map(|(want, have)| Some((have, ind.strip_prefix(want.as_str())?))) {
                Some((have, rest)) => format!("{have}{rest}{body}"),
                None => line.to_string(),
            },
        }
    }
}

// ------------------------------------------------------- line-based matching

#[derive(Clone, Copy, PartialEq, Eq)]
enum Same {
    TrailingSpace,
    Trimmed,
    Collapsed,
}

fn key(line: &str, same: Same) -> String {
    let p = plain(line);
    match same {
        Same::TrailingSpace => p.trim_end().to_string(),
        Same::Trimmed => p.trim().to_string(),
        Same::Collapsed => p.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

/// The edit as lines. A break both texts end with is left to the file.
struct LineEdit<'a> {
    old: Vec<&'a str>,
    new: Vec<&'a str>,
    /// `old_text` ends with a line break `new_text` does not have: the break goes too.
    takes_break: bool,
}

impl<'a> LineEdit<'a> {
    fn new(old: &'a str, new: &'a str) -> Self {
        let cut = |s: &'a str| s.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t));
        match (cut(old), cut(new)) {
            (Some(o), Some(n)) => Self { old: needle_lines(o), new: needle_lines(n), takes_break: false },
            (Some(o), None) => Self { old: needle_lines(o), new: if new.is_empty() { Vec::new() } else { needle_lines(new) }, takes_break: true },
            _ => Self { old: needle_lines(old), new: needle_lines(new), takes_break: false },
        }
    }
}

/// Puts the edit into the file's lines `window`: shared lines stay as they
/// are in the file, new ones are indented like it.
fn merge(window: &[Line], e: &LineEdit, shift: &Shift) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    for (op, line) in line_ops(&e.old, &e.new) {
        match op {
            ' ' => {
                out.push(window[i].text.to_string());
                i += 1;
            }
            '-' => i += 1,
            _ => out.push(shift.apply(line)),
        }
    }
    out
}

fn place(window: &[Line], at: usize, e: &LineEdit, shift: &Shift, eol: &str) -> Place {
    let merged = merge(window, e, shift);
    let (first, last) = (&window[0], &window[window.len() - 1]);
    let end = if e.takes_break { last.next } else { last.end };
    let mut text = merged.join(eol);
    if e.takes_break && !merged.is_empty() && e.new.is_empty() {
        text.clear();
    }
    Place { edits: vec![(first.start, end, text)], first_line: at + 1, last_line: at + window.len() }
}

/// `uneven`: also places whose indentation no single shift explains.
fn find_lines(hay_lines: &[Line], keys: &[String], e: &LineEdit, same: Same, uneven: bool, eol: &str) -> Vec<Place> {
    let want: Vec<String> = e.old.iter().map(|l| key(l, same)).collect();
    let n = want.len();
    if n == 0 || want.iter().all(String::is_empty) || hay_lines.len() < n {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut k = 0;
    while k + n <= hay_lines.len() {
        if keys[k..k + n] != want[..] {
            k += 1;
            continue;
        }
        let window = &hay_lines[k..k + n];
        let shift = if same == Same::TrailingSpace {
            Some(Shift::Same)
        } else {
            let pairs: Vec<(&str, &str)> = e.old.iter().zip(window).filter(|(o, _)| !o.trim().is_empty()).map(|(o, w)| (indent_of(o), indent_of(w.text))).collect();
            Shift::find(&pairs).or_else(|| if uneven { Shift::map(&pairs) } else { None })
        };
        match shift {
            Some(s) => {
                out.push(place(window, k, e, &s, eol));
                k += n;
            }
            None => k += 1,
        }
    }
    out
}

/// The one place where all lines that hold something stand in this order,
/// whatever blank lines are between them. The file keeps its own blank lines,
/// except between lines that go.
fn find_past_blanks(hay_lines: &[Line], e: &LineEdit, eol: &str) -> Option<Place> {
    let blank = |l: &str| l.trim().is_empty();
    let old: Vec<&str> = e.old.iter().copied().filter(|l| !blank(l)).collect();
    // (An edit of nothing but blank lines says nothing about where they are now.)
    if old.len() < 2 || e.new.iter().copied().filter(|l| !blank(l)).eq(old.iter().copied()) {
        return None;
    }
    let want: Vec<String> = old.iter().map(|l| key(l, Same::Trimmed)).collect();
    let (at, keys): (Vec<usize>, Vec<String>) = hay_lines.iter().enumerate().filter(|(_, l)| !blank(l.text)).map(|(i, l)| (i, key(l.text, Same::Trimmed))).unzip();
    let mut hits = keys.windows(want.len()).enumerate().filter(|(_, w)| *w == want).map(|(k, _)| k);
    let (Some(k), None) = (hits.next(), hits.next()) else { return None };
    let (first, last) = (at[k], at[k + want.len() - 1]);
    let window = &hay_lines[first..=last];
    let pairs: Vec<(&str, &str)> = old.iter().zip(&at[k..]).map(|(o, i)| (indent_of(o), indent_of(hay_lines[*i].text))).collect();
    let shift = Shift::find(&pairs).or_else(|| Shift::map(&pairs))?;
    let mut out: Vec<String> = Vec::new();
    let (mut i, mut went) = (0, false);
    for (op, line) in line_ops(&e.old, &e.new) {
        let empty = window.get(i).is_some_and(|l| blank(l.text));
        match op {
            '+' => out.push(shift.apply(line)),
            _ if blank(line) => {
                if empty {
                    if op == ' ' {
                        out.push(window[i].text.to_string());
                    }
                    i += 1;
                }
            }
            _ => {
                while blank(window[i].text) {
                    if !(went && op == '-') {
                        out.push(window[i].text.to_string());
                    }
                    i += 1;
                }
                if op == ' ' {
                    out.push(window[i].text.to_string());
                }
                went = op == '-';
                i += 1;
            }
        }
    }
    let end = if e.takes_break { hay_lines[last].next } else { hay_lines[last].end };
    Some(Place { edits: vec![(hay_lines[first].start, end, out.join(eol))], first_line: first + 1, last_line: last + 1 })
}

/// Applies only the changed parts of a longer edit, each found by its own
/// lines and up to three around it, like `patch` does.
fn find_hunks(hay_lines: &[Line], e: &LineEdit, eol: &str) -> Option<Place> {
    const CONTEXT: usize = 3;
    if e.old.len() < 4 || e.takes_break {
        return None;
    }
    let ops = line_ops(&e.old, &e.new);
    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| o.0 != ' ').map(|(i, _)| i).collect();
    if changed.is_empty() {
        return None;
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for c in changed {
        match groups.last_mut() {
            Some((_, end)) if c <= *end + 2 * CONTEXT => *end = c,
            _ => groups.push((c, c)),
        }
    }
    let keys: Vec<String> = hay_lines.iter().map(|l| key(l.text, Same::Trimmed)).collect();
    let mut edits = Vec::new();
    let (mut first, mut last) = (usize::MAX, 0);
    let mut from = 0;
    for (start, end) in groups {
        let lo = start.saturating_sub(CONTEXT);
        let hi = (end + CONTEXT + 1).min(ops.len());
        let part = LineEdit {
            old: ops[lo..hi].iter().filter(|o| o.0 != '+').map(|o| o.1).collect(),
            new: ops[lo..hi].iter().filter(|o| o.0 != '-').map(|o| o.1).collect(),
            takes_break: false,
        };
        // Two meaningful lines at least, or the place is a guess.
        if part.old.iter().filter(|l| l.trim().len() > 2).count() < 2 {
            return None;
        }
        let found = find_lines(hay_lines, &keys, &part, Same::Trimmed, false, eol);
        let [one] = &found[..] else { return None };
        if one.first_line <= from {
            return None;
        }
        from = one.last_line;
        first = first.min(one.first_line);
        last = last.max(one.last_line);
        edits.extend(one.edits.clone());
    }
    // Most of old_text has to be around there, or it was another function.
    let near_from = first.saturating_sub(e.old.len() + 1);
    let near_to = (last + e.old.len()).min(keys.len());
    let near: std::collections::HashSet<&str> = keys[near_from..near_to].iter().map(String::as_str).collect();
    let solid: Vec<String> = e.old.iter().map(|l| key(l, Same::Trimmed)).filter(|l| l.len() > 2).collect();
    let there = solid.iter().filter(|l| near.contains(l.as_str())).count();
    (there * 10 >= solid.len() * 6).then_some(Place { edits, first_line: first, last_line: last })
}

/// `\n`, `\t`, `\"`, `\'` and `\\` read as characters, when the text holds
/// written-out line breaks or quotes but is one line long.
fn unescape(s: &str) -> Option<String> {
    if !(s.contains("\\n") || s.contains("\\\"") || s.contains("\\t")) {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('n') => {
                out.push('\n');
                it.next();
            }
            Some('r') => {
                it.next();
            }
            Some('t') => {
                out.push('\t');
                it.next();
            }
            Some(&q @ ('"' | '\'' | '\\' | '`')) => {
                out.push(q);
                it.next();
            }
            _ => out.push('\\'),
        }
    }
    (out != s).then_some(out)
}

/// `old_text` pasted with `read_file`'s "12| " in front of every line.
pub fn strip_line_numbers(old: &str, new: &str) -> Option<(String, String)> {
    fn cut(line: &str) -> Option<&str> {
        let t = line.trim_start_matches([' ', '>']);
        let digits = t.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let rest = t[digits..].strip_prefix('|')?;
        Some(rest.strip_prefix(' ').unwrap_or(rest))
    }
    let strip = |s: &str, all: bool| -> Option<String> {
        let mut out = Vec::new();
        for l in s.split('\n') {
            match cut(l) {
                Some(r) => out.push(r),
                None if l.trim().is_empty() || !all => out.push(l),
                None => return None,
            }
        }
        Some(out.join("\n"))
    };
    if !old.lines().any(|l| cut(l).is_some()) {
        return None;
    }
    Some((strip(old, true)?, strip(new, false)?))
}

/// Where `old` is in `hay`. Loose readings are used only when they find
/// exactly one place; `all` (replace every occurrence) allows just the ones
/// that differ in line breaks, punctuation, accents and trailing spaces.
pub fn locate(hay: &str, old: &str, new: &str, all: bool) -> Option<Located> {
    if old.is_empty() {
        return None;
    }
    let eol = line_break(hay);
    // Text over several lines of a CRLF file goes through the normalized
    // search, which keeps CR and LF together at the edges.
    let literal = if old.contains('\n') && hay.contains("\r\n") { "" } else { old };
    let text = if eol == "\r\n" || new.contains("\r\n") { with_line_breaks(new, eol) } else { new.to_string() };
    let mut numbers: Option<LineNumbers> = None;
    let exact: Vec<Place> = hay
        .match_indices(literal)
        // (Not `ma` in a `mạ` whose accent is a character of its own.)
        .filter(|(a, m)| !literal.is_empty() && !hay[a + m.len()..].starts_with(joins))
        .map(|(a, m)| {
            let n = numbers.get_or_insert_with(|| LineNumbers::of(hay));
            Place { edits: vec![(a, a + m.len(), text.clone())], first_line: n.at(a), last_line: n.at((a + m.len()).saturating_sub(1)) }
        })
        .collect();
    if !exact.is_empty() {
        return Some(Located { how: How::Exact, places: exact });
    }
    for (alike, how) in [(Alike::Same, How::LineEndings), (Alike::Plain, How::Punctuation), (Alike::Composed, How::Accents)] {
        // (Without such letters there is nothing new to find.)
        if alike == Alike::Composed && (hay.is_ascii() || !hay.contains(joins) && !old.contains(joins)) {
            break;
        }
        let places = find_normalized(hay, old, new, alike, eol);
        if !places.is_empty() {
            return Some(Located { how, places });
        }
    }
    let hay_lines = lines_of(hay);
    let e = LineEdit::new(old, new);
    let lines_as = |same: Same, uneven: bool| {
        let keys: Vec<String> = hay_lines.iter().map(|l| key(l.text, same)).collect();
        find_lines(&hay_lines, &keys, &e, same, uneven, eol)
    };
    let places = lines_as(Same::TrailingSpace, false);
    if !places.is_empty() {
        return Some(Located { how: How::TrailingSpace, places });
    }
    if all {
        return None;
    }
    // A single short line without its indentation is found as a substring
    // already; here it has to say something.
    let solid = e.old.iter().map(|l| l.trim().len()).sum::<usize>() >= 8;
    if solid {
        for (same, uneven, how) in [(Same::Trimmed, false, How::Indentation), (Same::Collapsed, false, How::Spacing), (Same::Trimmed, true, How::Indentation), (Same::Collapsed, true, How::Spacing)] {
            let places = lines_as(same, uneven);
            if !places.is_empty() {
                return Some(Located { how, places });
            }
        }
        if let Some(p) = find_past_blanks(&hay_lines, &e, eol) {
            return Some(Located { how: How::BlankLines, places: vec![p] });
        }
    }
    if let Some(un) = unescape(old) {
        let un_new = unescape(new).unwrap_or_else(|| new.to_string());
        if let Some(l) = locate(hay, &un, &un_new, false).filter(|l| l.places.len() == 1 && l.how != How::Hunks) {
            return Some(Located { how: How::Escapes, places: l.places });
        }
    }
    find_hunks(&hay_lines, &e, eol).map(|p| Located { how: How::Hunks, places: vec![p] })
}

/// [`locate`] for somebody who saw `�` for each broken byte of `hay`: in the text
/// as it was shown, where lines that differ only in such a byte are alike. What
/// goes to a place gets the bytes of that place, or those it had in `was`.
fn locate_shown(was: &str, hay: &str, old: &str, new: &str, all: bool) -> Option<Located> {
    let broken = text_file::broken_at(hay);
    if broken.is_empty() || !old.contains('\u{fffd}') && !new.contains('\u{fffd}') {
        return locate(hay, old, new, all);
    }
    let mut found = locate(&text_file::readable(hay.to_string()), old, new, all)?;
    let real = |at: usize| at + broken.partition_point(|b| *b < at);
    // (The whole file is looked through for a few places only.)
    let was = if found.places.len() <= 20 { was } else { "" };
    for (from, to, text) in found.places.iter_mut().flat_map(|p| p.edits.iter_mut()) {
        (*from, *to) = (real(*from), real(*to));
        *text = text_file::restored_at(was, &hay[*from..*to], text);
    }
    Some(found)
}

/// `hay` with the places replaced (they must not overlap).
pub fn apply(hay: &str, places: &[&Place]) -> String {
    let mut edits: Vec<&(usize, usize, String)> = places.iter().flat_map(|p| p.edits.iter()).collect();
    edits.sort_by_key(|e| (e.0, e.1));
    let mut out = String::with_capacity(hay.len() + edits.iter().map(|e| e.2.len()).sum::<usize>());
    let mut last = 0;
    for (start, end, text) in edits {
        if *start < last {
            continue;
        }
        out.push_str(&hay[last..*start]);
        out.push_str(text);
        last = *end;
    }
    out.push_str(&hay[last..]);
    out
}

// ------------------------------------------------------------------ editing

/// Which of several places is meant. A text that is there once needs none of
/// this: whatever a call says about line or occurrence, that place is meant.
/// `all` counts before `line`, `line` before `occurrence`.
#[derive(Debug, Clone, Default)]
pub struct Pick {
    pub all: bool,
    /// 1-based.
    pub occurrence: Option<usize>,
    /// A 1-based line in or near the match (line numbers move with every edit).
    pub line: Option<usize>,
    /// How many replacements there should be.
    pub expected: Option<usize>,
    /// The first place after this 1-based line (hunks of a patch come in order).
    pub after: Option<usize>,
    /// Of the places after it, the one nearest to this line,
    pub near: Option<usize>,
    /// or the last one.
    pub last: bool,
}

#[derive(Debug, Clone)]
pub struct Edited {
    pub text: String,
    pub count: usize,
    /// 1-based lines of the (first) place, in the old text.
    pub first_line: usize,
    pub last_line: usize,
    /// The last line of that place in the new text (it begins at `first_line`);
    /// the one above it when whole lines went.
    pub now_to: usize,
    pub how: How,
    /// What to know about the choice of the place.
    pub note: Option<String>,
    /// With `Pick::after`: the lines of the places that would have fitted as well.
    pub others: Vec<usize>,
}

/// The place `line` means: the one that covers it, else one that is clearly
/// nearer than every other.
fn place_near(places: &[Place], line: usize) -> Option<&Place> {
    let away = |p: &Place| if line < p.first_line { p.first_line - line } else { line.saturating_sub(p.last_line) };
    let mut near: Vec<&Place> = places.iter().collect();
    near.sort_by_key(|p| away(p));
    let (best, next) = (away(near.first()?), near.get(1).map_or(usize::MAX, |p| away(p)));
    (best <= 30 && next > best * 2).then(|| near[0])
}

/// Replaces `old` with `new` in `hay`. The error says what to do about it.
pub fn edit_text(hay: &str, old: &str, new: &str, name: &str, pick: &Pick) -> Result<Edited, String> {
    edit_staged(hay, hay, old, new, name, pick)
}

/// [`edit_text`] where other edits of the same call have changed `hay` already: a row
/// that one of them took out, and this one puts in, stands only in `was`, the file as it
/// was shown.
pub fn edit_staged(was: &str, hay: &str, old: &str, new: &str, name: &str, pick: &Pick) -> Result<Edited, String> {
    let found = locate_shown(was, hay, old, new, pick.all).or_else(|| {
        let (o, n) = strip_line_numbers(old, new)?;
        locate_shown(was, hay, &o, &n, pick.all)
    });
    let Some(mut found) = found else { return Err(explain_miss(&text_file::readable(hay.to_string()), old, new, name)) };
    if new.is_empty() {
        take_breaks(hay, &mut found.places, pick.all);
    }
    replace(hay, &found, name, pick)
}

/// Lines that are deleted take their line break along, or an empty line would
/// stay behind. Never where only a part of a line goes: two would be joined.
fn take_breaks(hay: &str, places: &mut [Place], all: bool) {
    let lines = |p: &Place| {
        let [(from, to, _)] = p.edits[..] else { return false };
        let starts = from == 0 || hay[..from].ends_with('\n');
        let ends = ["\n", "\r\n"].iter().any(|b| hay[to..].starts_with(b));
        starts && ends && !hay[from..to].ends_with('\n') && !hay[from..to].trim().is_empty()
    };
    // (Every `x` of a text: one that has a line for itself is no reason.)
    if all && !places.iter().all(lines) {
        return;
    }
    for p in places.iter_mut().filter(|p| lines(p)) {
        p.edits[0].1 += if hay[p.edits[0].1..].starts_with('\r') { 2 } else { 1 };
    }
}

/// Replaces the lines `old` with the lines `new`, as a patch says it; `None`
/// when they do not stand in `hay` just so.
pub fn edit_lines(hay: &str, old: &[String], new: &[String], name: &str, pick: &Pick) -> Option<Result<Edited, String>> {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.iter().map(String::as_str).collect(), new.iter().map(String::as_str).collect());
    let (lines, eol) = (lines_of(hay), line_break(hay));
    let ops = line_ops(&old, &new);
    let mut places = Vec::new();
    for (k, window) in lines.windows(old.len().max(1)).enumerate() {
        if !window.iter().map(|l| l.text).eq(old.iter().copied()) {
            continue;
        }
        let mut text = String::new();
        let mut own = window.iter();
        for (op, line) in &ops {
            if *op != '+' {
                // Lines that stay keep their own break.
                text.push_str(own.next().filter(|_| *op == ' ').map_or("", |l| &hay[l.start..l.next]));
                continue;
            }
            if !text.is_empty() && !text.ends_with('\n') {
                text.push_str(eol);
            }
            text.push_str(line);
            text.push_str(eol);
        }
        let last = window.last()?;
        // The file ended without a break.
        if last.next == last.end {
            text.truncate(text.strip_suffix(eol).map_or(text.len(), str::len));
        }
        places.push(Place { edits: vec![(window[0].start, last.next, text)], first_line: k + 1, last_line: k + window.len() });
    }
    (!places.is_empty()).then(|| replace(hay, &Located { how: How::Exact, places }, name, pick))
}

/// Puts the new text at the place that is meant.
fn replace(hay: &str, found: &Located, name: &str, pick: &Pick) -> Result<Edited, String> {
    let places = &found.places;
    let mut others = Vec::new();
    let lines = || places.iter().take(10).map(|p| p.first_line.to_string()).collect::<Vec<_>>().join(", ");
    let mut note = None;
    let chosen: Vec<&Place> = if pick.all || places.len() == 1 {
        places.iter().collect()
    } else if let Some(line) = pick.line {
        let Some(p) = place_near(places, line) else {
            return Err(format!("old_text appears {} times in {name} (lines {}) and line {line} does not say which one is meant. Add surrounding lines to make it unique.", places.len(), lines()));
        };
        if !(p.first_line..=p.last_line).contains(&line) {
            note = Some(format!("line_hint {line} is not in the match: of {} places the nearest one was changed", places.len()));
        }
        vec![p]
    } else if let Some(n) = pick.occurrence {
        match places.get(n.wrapping_sub(1)) {
            Some(p) => vec![p],
            None => return Err(format!("occurrence {n} requested but old_text appears {} times in {name} (lines {})", places.len(), lines())),
        }
    } else if let Some(from) = pick.after.and_then(|a| places.iter().position(|p| p.first_line > a)) {
        let behind = &places[from..];
        let i = match pick.near {
            Some(n) => (0..behind.len()).min_by_key(|i| behind[*i].first_line.abs_diff(n)).unwrap_or(0),
            None if pick.last => behind.len() - 1,
            None => 0,
        };
        others = behind.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| p.first_line).collect();
        vec![&behind[i]]
    } else {
        return Err(format!(
            "old_text appears {} times in {name} (lines {}). Add surrounding lines to make it unique, or give line_hint (a line in the place you mean), or replace_all=true to change all of them.",
            places.len(),
            lines()
        ));
    };
    if let Some(want) = pick.expected.filter(|w| *w != chosen.len()) {
        return Err(format!("expected {want} replacement(s) in {name} but {} would be made", chosen.len()));
    }
    let text = apply(hay, &chosen);
    let grown = (text.matches('\n').count() as i64 - hay.matches('\n').count() as i64) / chosen.len() as i64;
    let (first_line, last_line) = (chosen[0].first_line, chosen[0].last_line);
    // (Where nothing was put in its stead, it is the line above.)
    let nothing = chosen[0].edits.iter().all(|e| e.2.is_empty()) && last_line as i64 + grown < first_line as i64;
    let now_to = if nothing { first_line - 1 } else { (last_line as i64 + grown).max(first_line as i64) as usize };
    Ok(Edited { text, count: chosen.len(), first_line, last_line, now_to, how: found.how, note, others })
}

// ---------------------------------------------------------------- messages

fn letters(a: &str, b: &str) -> f32 {
    // Share of character pairs two lines have in common (Dice): cheap and good
    // enough to say "this line is nearly that one".
    let grams = |s: &str| {
        let c: Vec<char> = s.chars().collect();
        c.windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>()
    };
    let (ga, mut gb) = (grams(a), grams(b));
    if ga.is_empty() || gb.is_empty() {
        return if a == b { 1.0 } else { 0.0 };
    }
    let total = ga.len() + gb.len();
    let mut hit = 0;
    for g in ga {
        if let Some(i) = gb.iter().position(|x| *x == g) {
            gb.swap_remove(i);
            hit += 1;
        }
    }
    2.0 * hit as f32 / total as f32
}

/// The window of the file that looks most like `old`: its first line (0-based)
/// and, per line, whether it matches. `None` when nothing resembles it.
fn nearest(hay_lines: &[Line], old: &[&str]) -> Option<(usize, Vec<bool>)> {
    let want: Vec<String> = old.iter().map(|l| key(l, Same::Collapsed)).take(40).collect();
    let n = want.len().min(hay_lines.len());
    if n == 0 {
        return None;
    }
    let keys: Vec<String> = hay_lines.iter().map(|l| key(l.text, Same::Collapsed)).collect();
    let solid = |s: &str| s.len() > 2;
    let mut scored: Vec<(usize, usize)> = Vec::new();
    for k in 0..=keys.len() - n {
        let hits = (0..n).filter(|&j| solid(&want[j]) && keys[k + j] == want[j]).count();
        scored.push((hits, k));
    }
    let best_hits = scored.iter().map(|s| s.0).max().unwrap_or(0);
    // Too many windows to compare letter by letter: the best by whole lines,
    // or for texts without a single equal line all of a smaller file.
    let mut candidates: Vec<usize> = scored.iter().filter(|s| s.0 == best_hits).map(|s| s.1).collect();
    if best_hits == 0 && keys.len() * n > 60_000 {
        return None;
    }
    candidates.truncate(4_000);
    let mut best: Option<(f32, usize)> = None;
    for k in candidates {
        let s: f32 = (0..n).map(|j| if keys[k + j] == want[j] { 1.0 } else { letters(&keys[k + j], &want[j]) }).sum::<f32>() / n as f32;
        if best.is_none_or(|(b, _)| s > b) {
            best = Some((s, k));
        }
    }
    let (score, k) = best?;
    (score >= 0.45).then(|| (k, (0..n).map(|j| keys[k + j] == want[j]).collect()))
}

/// Why `old` was not found, with the closest place in the file.
pub fn explain_miss(hay: &str, old: &str, new: &str, name: &str) -> String {
    let mut msg = format!("old_text not found in {name}.");
    if new.trim().len() >= 12 && !old.contains(new) && !new.contains(old) {
        let lf = hay.replace("\r\n", "\n");
        if let Some(at) = lf.find(&new.replace("\r\n", "\n")) {
            msg.push_str(&format!(" The file already contains new_text at line {}: this change may have been made already.", line_of(&lf, at)));
            return msg;
        }
    }
    let hay_lines = lines_of(hay);
    let old_lines = needle_lines(old.trim_matches(['\r', '\n']));
    let Some((k, same)) = nearest(&hay_lines, &old_lines) else {
        msg.push_str(" Nothing in the file looks like it: read the file (or grep for a distinctive part) and copy the text from there.");
        return msg;
    };
    let hits = same.iter().filter(|s| **s).count();
    let n = same.len();
    // Every word is right: what differs is the space in front of the lines.
    let raw: Vec<bool> = (0..n).map(|j| key(hay_lines[k + j].text, Same::TrailingSpace) == key(old_lines[j], Same::TrailingSpace)).collect();
    let only_indent = hits == n && n == old_lines.len() && raw.contains(&false);
    let same = if only_indent { raw } else { same };
    let shown = n.min(24);
    let mut rows = Vec::new();
    for j in 0..shown {
        rows.push(format!("{} {}| {}", if same[j] { ' ' } else { '!' }, k + j + 1, clip(hay_lines[k + j].text, 240)));
    }
    if n > shown {
        rows.push(format!("  … {} more line(s)", n - shown));
    }
    let how = if only_indent { "the words are the same, only the indentation differs; '!' marks those lines".to_string() } else { format!("{hits} of {n} lines are the same; '!' marks the ones that differ") };
    msg.push_str(&format!(" The closest text is at lines {}-{} ({how}):\n{}\nCopy old_text from these lines, without the line numbers, and try again.", k + 1, k + n, rows.join("\n")));
    msg
}

/// A line standing for code that was left out ("// ... rest of the code"),
/// which would be written into the file as it is.
pub fn omission(new: &str, old: &str, hay: &str) -> Option<String> {
    const PHRASES: &[&str] = &[
        "rest of", "remaining", "existing code", "existing content", "existing method", "existing function", "existing import", "unchanged", "same as before", "same as above", "previous code", "other code",
        "other methods", "other functions", "keep the", "omitted", "phần còn lại", "giữ nguyên", "như cũ", "các hàm khác", "không đổi",
    ];
    // What else such a line is made of: a word that is not here tells of
    // something ("giữ nguyên giá cho khách quen…").
    const WORDS: &[&str] = &[
        "the", "of", "this", "that", "code", "file", "files", "function", "functions", "method", "methods", "class", "classes", "component", "components", "module", "implementation", "content", "contents", "section", "sections",
        "line", "lines", "logic", "import", "imports", "definition", "definitions", "body", "script", "page", "template", "styles", "handlers", "tests", "as", "is", "are", "it", "in", "same", "above", "below", "before", "unchanged",
        "remain", "remains", "stay", "stays", "here", "goes", "go", "omitted", "for", "brevity", "existing", "rest", "remaining", "other", "and", "all", "previous", "original", "keep", "các", "phần", "hàm", "mã", "lớp", "tệp", "nội",
        "dung", "đoạn", "dòng", "của", "còn", "lại", "giữ", "nguyên", "như", "cũ", "trên", "dưới", "bên", "ở", "đây", "khác", "không", "đổi", "thay", "gì", "này", "và", "vẫn", "được", "bản", "gốc", "trước", "đó", "phía", "sau",
        "your", "html", "css", "js", "jsx", "config", "settings", "route", "routes", "handler", "props", "state", "variables", "fields", "style", "rules", "test", "case", "cases", "app", "chương", "trình", "trang", "đã", "có", "biến",
        "cấu", "hình",
    ];
    for line in new.lines() {
        let t = line.trim();
        if t.len() > 120 || !(t.contains("...") || t.contains('…')) {
            continue;
        }
        let body = t.trim_start_matches(['/', '#', '*', '-', '<', '!', ';', '(', '{', '%', ' ']);
        let marked = body.len() < t.len();
        let low = body.to_lowercase();
        let end = low.trim_end_matches(['*', '/', '-', '>', '}', ')', '%', ' ']);
        let comment = ["//", "/*", "<!--", "{/*"].iter().any(|m| t.starts_with(m)) && (end.ends_with("...") || end.ends_with('…'));
        // "// ... rest of the code" or "# existing code ...", not "# wait for the remaining tasks...",
        // "// keep the socket open while typing..." or an item of a list.
        let stands_for = if body.starts_with("...") || body.starts_with('…') {
            PHRASES.iter().any(|p| low.contains(p))
        } else {
            !t.starts_with("- ")
                && PHRASES.iter().any(|p| {
                    let Some(rest) = low.trim_start_matches("the ").strip_prefix(p) else { return false };
                    // ("existing imports")
                    let rest = rest.strip_prefix('s').unwrap_or(rest);
                    let words = || rest.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
                    // "rest of the UserService class ..." has a name in it.
                    let named = *p == "rest of" && words().any(|w| matches!(w, "class" | "function" | "method" | "component" | "module" | "file"));
                    // A comment that breaks off there may name what it stands for: "remaining menu items ...".
                    let names = comment && !matches!(*p, "keep the" | "giữ nguyên" | "không đổi") && !rest.contains(|c: char| c.is_numeric() || ",:;=+(".contains(c));
                    words().filter(|w| !WORDS.contains(w)).count() <= if names { 2 } else { usize::from(named) }
                })
        };
        if marked && stands_for && !old.contains(t) && !hay.contains(t) {
            return Some(t.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(hay: &str, old: &str, new: &str) -> (How, String) {
        let l = locate(hay, old, new, false).unwrap_or_else(|| panic!("not found: {old:?}"));
        assert_eq!(l.places.len(), 1, "{:?}", l.places);
        (l.how, apply(hay, &[&l.places[0]]))
    }

    /// A word that stands in every line of a table: its places are numbered in
    /// one go.
    #[test]
    fn many_places_take_no_time() {
        let hay = "12;Áo thun;150000\n".repeat(40_000);
        let t = std::time::Instant::now();
        let l = locate(&hay, ";", ",", true).unwrap();
        assert_eq!((l.places.len(), l.places[0].first_line, l.places[79_999].first_line), (80_000, 1, 40_000));
        let l = locate(&hay, "Áo\u{a0}thun", "Áo len", true).unwrap();
        assert_eq!((l.places.len(), l.places[39_999].last_line), (40_000, 40_000));
        assert!(t.elapsed().as_secs() < 20, "{:?}", t.elapsed());
        let text = "a\r\nb\n\nc";
        let n = LineNumbers::of(text);
        assert!((0..=text.len()).all(|i| n.at(i) == line_of(text, i)));
    }

    #[test]
    fn line_breaks_of_the_file_are_kept() {
        let hay = "a\r\nb\r\nc\r\n";
        assert_eq!(edit(hay, "a\nb\n", "a\nB\nB2\n"), (How::LineEndings, "a\r\nB\r\nB2\r\nc\r\n".into()));
        assert_eq!(edit(hay, "\nb", "\nx"), (How::LineEndings, "a\r\nx\r\nc\r\n".into()));
        assert_eq!(edit(hay, "b", "b1\nb2"), (How::Exact, "a\r\nb1\r\nb2\r\nc\r\n".into()));
        assert_eq!(edit(hay, "b\n", ""), (How::LineEndings, "a\r\nc\r\n".into()));
        // A mostly-LF file stays LF.
        assert_eq!(edit("a\nb\nc\n", "a\r\nb", "x\r\ny"), (How::LineEndings, "x\ny\nc\n".into()));
    }

    #[test]
    fn typographic_characters_stay_in_unchanged_text() {
        let hay = "say(“xin chào” – it’s fine, 1);\n";
        let (how, out) = edit(hay, "say(\"xin chào\" - it's fine, 1);", "say(\"xin chào\" - it's fine, 2);");
        assert_eq!((how, out.as_str()), (How::Punctuation, "say(“xin chào” – it’s fine, 2);\n"));
    }

    #[test]
    fn accents_in_two_pieces_are_found_and_stay() {
        let apart = |t: &str| t.nfd().collect::<String>();
        let hay = format!("{}\r\n{}\r\n", apart("tiếng Việt ổn"), apart("dòng hai, được"));
        // The new word as it was sent, the rest of the line as it was.
        let (how, out) = edit(&hay, "tiếng Việt ổn", "tiếng Việt rất ổn");
        assert_eq!((how, out), (How::Accents, format!("{}\r\n{}\r\n", apart("tiếng Việt ").to_string() + "rất " + &apart("ổn"), apart("dòng hai, được"))));
        let (_, out) = edit(&hay, "ổn\ndòng hai", "ổn\ndòng thứ hai");
        assert_eq!(out, format!("{}\r\n{}\r\n", apart("tiếng Việt ổn"), apart("dòng ") + "thứ " + &apart("hai, được")));
        // A letter whose accent changes goes as a whole.
        let (_, out) = edit(&hay, "được", "đuọc");
        assert_eq!(out, format!("{}\r\n{}đuọc\r\n", apart("tiếng Việt ổn"), apart("dòng hai, ")));
        // The other way round, and in the looser readings and hints.
        assert_eq!(edit("là ổn\n", &apart("là ổn"), "là tốt"), (How::Accents, "là tốt\n".into()));
        let (how, out) = edit(&format!("    {}\n    x()\n", apart("# chú ý đây")), "# chú ý đây\nx()", "# chú ý đây\ny()");
        assert_eq!((how, out), (How::Indentation, format!("    {}\n    y()\n", apart("# chú ý đây"))));
        assert!(explain_miss(&hay, "tiếng Việt ổn\ndòng ba", "x", "a").contains("  1| ") );
        // No accent is torn off a letter.
        assert!(locate(&apart("mạ"), "ma", "x", false).is_none());
    }

    #[test]
    fn a_line_that_goes_takes_its_break_along() {
        let gone = |hay: &str, old: &str| edit_text(hay, old, "", "a", &Pick::default()).unwrap();
        for (hay, old, want, now_to) in [
            ("| A | 5% |\n| B | 10% |\n| C | 8% |\n", "| B | 10% |", "| A | 5% |\n| C | 8% |\n", 1),
            ("import os\r\nimport re\r\n\r\nx\r\n", "import os\nimport re", "\r\nx\r\n", 0),
            ("a\nb\nc", "c", "a\nb\n", 3),
            ("def f():\n    a()   \n    b()\n", "    a()\n    b()", "def f():\n", 1),
            ("def f():\n\ta()\n\tif c:\n\t\td()\nx\n", "    if c:\n        d()", "def f():\n\ta()\nx\n", 2),
            // With its break it was right already.
            ("a\nb\n\nc\n", "b\n", "a\n\nc\n", 1),
            // A part of a line goes alone: nothing is joined.
            ("a b\nc\n", " b", "a\nc\n", 1),
            ("  a\nc\n", "a", "  \nc\n", 1),
            ("ab\ncd\ne\n", "b\ncd", "a\ne\n", 1),
            ("a\n   \nb\n", "   ", "a\n\nb\n", 2),
        ] {
            let e = gone(hay, old);
            assert_eq!((e.text.as_str(), e.now_to), (want, now_to), "{old:?} in {hay:?}");
        }
        // All of them: only when each is a line of its own.
        let all = |hay: &str, old: &str| edit_text(hay, old, "", "a", &Pick { all: true, ..Pick::default() }).unwrap().text;
        assert_eq!(all("x\na\nx\nx\n", "x"), "a\n");
        assert_eq!(all("x\na x\n", "x"), "\na \n");
    }

    #[test]
    fn lines_of_a_patch_are_whole_lines() {
        let own = |t: &[&str]| t.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        let edit = |hay: &str, old: &[&str], new: &[&str], after: usize| edit_lines(hay, &own(old), &own(new), "a", &Pick { after: Some(after), ..Pick::default() }).map(|e| e.unwrap());
        let hay = "import os.path\nimport os\n\nx\nimport os\n";
        let e = edit(hay, &["import os"], &["import re"], 0).unwrap();
        assert_eq!((e.first_line, e.now_to, e.others.clone()), (2, 2, vec![5]));
        let e = edit(hay, &["import os"], &[], 2).unwrap();
        assert_eq!((e.text.as_str(), e.first_line, e.now_to), ("import os.path\nimport os\n\nx\n", 5, 4));
        // The empty line belongs to it.
        assert_eq!(edit(hay, &["import os", ""], &["import os"], 0).unwrap().text, "import os.path\nimport os\nx\nimport os\n");
        assert!(edit(hay, &["x", ""], &["x"], 0).is_none() && edit(hay, &["import"], &[], 0).is_none() && edit("", &["x"], &[], 0).is_none());
        // Line breaks stay as they are, also none at the end.
        assert_eq!(edit("a\r\nb\nc\r\nd", &["b", "c", "d"], &["b", "x", "c", "e"], 0).unwrap().text, "a\r\nb\nx\r\nc\r\ne");
        assert_eq!(edit("a\nb", &["b"], &["b", "c"], 0).unwrap().text, "a\nb\nc");
        assert_eq!(edit("a\nb", &["b"], &[], 0).unwrap().text, "a\n");
        assert_eq!(edit("a\nb\n", &["b"], &[""], 0).unwrap().text, "a\n\n");
    }

    #[test]
    fn trailing_space_and_blank_lines() {
        let hay = "fn a() {   \n    x();\n\n    y();\n}\n";
        let (how, out) = edit(hay, "fn a() {\n    x();\n\n    y();\n}", "fn a() {\n    x();\n\n    z();\n}");
        assert_eq!(how, How::TrailingSpace);
        assert_eq!(out, "fn a() {   \n    x();\n\n    z();\n}\n");
    }

    #[test]
    fn indentation_is_moved_to_the_files() {
        let hay = "impl A {\n        fn a() {\n            one();\n        }\n}\n";
        let (how, out) = edit(hay, "fn a() {\n    one();\n}", "fn a() {\n    if x {\n        one();\n    }\n}");
        assert_eq!(how, How::Indentation);
        assert_eq!(out, "impl A {\n        fn a() {\n            if x {\n                one();\n            }\n        }\n}\n");
        // Two columns in old_text, tabs in the file.
        let hay = "if a:\n\tb()\n\tif c:\n\t\td()\n";
        let (how, out) = edit(hay, "  b()\n  if c:\n    d()", "  b()\n  if c:\n    d()\n    e()");
        assert_eq!((how, out.as_str()), (How::Indentation, "if a:\n\tb()\n\tif c:\n\t\td()\n\t\te()\n"));
        // Indentation that fits no single shift is refused.
        assert!(locate("a:\n    b()\n      c()\n", "a:\n  b()\n  c()", "a:\n  b()\n  d()", false).is_none());
    }

    #[test]
    fn uneven_indentation_goes_depth_by_depth() {
        let hay = "a:\n    b()\n    if c:\n          d()\n";
        let (how, out) = edit(hay, "a:\n  b()\n  if c:\n    d()", "a:\n  b()\n  if c:\n    if e:\n      d()\n  f()");
        assert_eq!((how, out.as_str()), (How::Indentation, "a:\n    b()\n    if c:\n          if e:\n            d()\n    f()\n"));
        // One depth that stands for two is a guess: refused, and said why.
        let hay = "a:\n    b()\n      c()\n";
        let msg = edit_text(hay, "a:\n  b()\n  c()", "a:\n  b()\n  d()", "x.py", &Pick::default()).unwrap_err();
        assert!(msg.contains("only the indentation differs") && msg.contains("! 2|     b()") && msg.contains("  1| a:") && !msg.contains("3 of 3"), "{msg}");
        // A place one shift explains is preferred to one that needs more.
        let hay = "  x(1)\n  y(2)\n---\n x(1)\n    y(2)\n";
        assert_eq!(locate(hay, "x(1)\ny(2)", "x(1)\nz(2)", false).unwrap().places.len(), 1);
    }

    #[test]
    fn a_forgotten_blank_line_does_not_matter() {
        let hay = "fn a() {\n    one();\n\n    two();\n    three();\n}\n";
        let (how, out) = edit(hay, "fn a() {\n    one();\n    two();\n    three();\n}", "fn a() {\n    one();\n    2();\n    three();\n}");
        assert_eq!((how, out.as_str()), (How::BlankLines, "fn a() {\n    one();\n\n    2();\n    three();\n}\n"));
        // Blank lines the file does not have, and lines that go with the blank one between them.
        let (_, out) = edit(hay, "    two();\n\n    three();", "    two();\n\n    3();");
        assert!(out.contains("    two();\n    3();\n}"), "{out}");
        let (_, out) = edit(hay, "    one();\n    two();\n    three();\n", "    three();\n");
        assert_eq!(out, "fn a() {\n    three();\n}\n");
        // Two such places, or nothing but blank lines to change: refused.
        let twice = "one();\n\ntwo();\none();\n\n\ntwo();\n";
        assert!(locate(twice, "one();\ntwo();", "one();\n2();", false).is_none());
        assert!(locate(hay, "one();\n    two();", "one();\n\n\n    two();", false).is_none());
    }

    #[test]
    fn one_place_needs_no_selector() {
        let hay: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        let pick = |line, occurrence, all| Pick { line, occurrence, all, ..Default::default() };
        for p in [pick(Some(40), None, false), pick(Some(12), Some(1), false), pick(None, Some(3), false)] {
            let e = edit_text(&hay, "line 43\n", "line 43\nmore\n", "a", &p).unwrap();
            assert_eq!((e.first_line, e.now_to), (43, 44));
        }
        // Of several places the one in or near that line.
        let hay = format!("{}same\n{}same\n", "a\n".repeat(9), "b\n".repeat(189));
        let e = edit_text(&hay, "same", "other", "a", &pick(Some(198), Some(1), false)).unwrap();
        assert!(e.first_line == 200 && e.note.unwrap().contains("line_hint 198"));
        assert!(edit_text(&hay, "same", "other", "a", &pick(Some(200), None, false)).unwrap().note.is_none());
        let msg = edit_text(&hay, "same", "other", "a", &pick(Some(100), None, false)).unwrap_err();
        assert!(msg.contains("lines 10, 200") && msg.contains("does not say which"), "{msg}");
        assert_eq!(edit_text(&hay, "same", "other", "a", &pick(Some(10), None, true)).unwrap().count, 2);
        // Neighbours that are both near: not decided by a line.
        assert!(edit_text("x\nx\ny\nx\n", "x", "z", "a", &pick(Some(3), None, false)).is_err());
    }

    #[test]
    fn what_moved_and_what_is_there_now() {
        let old: String = (1..=60).map(|i| format!("{i}\n")).collect();
        let new = old.replacen("12\n", "12\na\nb\nc\n", 1).replacen("40\n", "40\nd\ne\n", 1);
        assert_eq!(moved(&old, &new).unwrap(), "the lines from 13 on moved by +3, from 41 on moved by +5");
        assert_eq!(moved(&old, &old.replacen("7\n", "seven\n", 1)), None);
        assert_eq!(moved("a\nb\n", "a\nb\nc\n"), None, "nothing below it");
        assert_eq!(numbered(&old, 5, 6), "3| 3\n4| 4\n5| 5\n6| 6\n7| 7\n8| 8");
        let long = numbered(&old, 3, 58);
        assert!(long.lines().count() == 30 && long.starts_with("1| 1\n") && long.ends_with("\n60| 60") && long.contains("\n… lines 21-51 …\n52| "), "{long}");
    }

    #[test]
    fn spacing_and_escapes() {
        let (how, _) = edit("let  x =   compute( 1 );\n", "let x = compute( 1 );", "let x = compute( 2 );");
        assert_eq!(how, How::Spacing);
        let (how, out) = edit("print(\"a\")\nprint(\"b\")\n", "print(\\\"a\\\")\\nprint(\\\"b\\\")", "print(\\\"a\\\")\\nprint(\\\"c\\\")");
        assert_eq!((how, out.as_str()), (How::Escapes, "print(\"a\")\nprint(\"c\")\n"));
    }

    #[test]
    fn a_wrong_context_line_is_not_written_back() {
        let hay = "start\nkeep 1\ntimeout = 30\nkeep 2\nkeep 3\nkeep 4\nlet a = 1;\nkeep 5\nkeep 6\nend\n";
        // The model remembers `timeout = 20` and changes only `let a`.
        let old = "keep 1\ntimeout = 20\nkeep 2\nkeep 3\nkeep 4\nlet a = 1;\nkeep 5\nkeep 6\n";
        let new = "keep 1\ntimeout = 20\nkeep 2\nkeep 3\nkeep 4\nlet a = 2;\nkeep 5\nkeep 6\n";
        let (how, out) = edit(hay, old, new);
        assert_eq!(how, How::Hunks);
        assert_eq!(out, hay.replace("let a = 1;", "let a = 2;"));
        // The changed line itself is wrong: refused, and the message shows it.
        let old = "keep 1\ntimeout = 20\nkeep 2\nkeep 3\nkeep 4\n";
        assert!(locate(hay, old, &old.replace("20", "60"), false).is_none());
        let msg = explain_miss(hay, old, &old.replace("20", "60"), "a.txt");
        assert!(msg.contains("lines 2-6") && msg.contains("! 3| timeout = 30") && msg.contains("  2| keep 1"), "{msg}");
    }

    #[test]
    fn several_places_are_all_reported() {
        let hay = "x = 1;\ny\nx = 1;\n";
        assert_eq!(locate(hay, "x = 1;", "x = 2;", false).unwrap().places.len(), 2);
        let l = locate("  x = 1;  \r\n  x = 1;\r\n", "  x = 1;\n", "  x = 2;\n", true).unwrap();
        assert_eq!(l.places.len(), 1, "exact line wins: {l:?}");
    }

    #[test]
    fn line_numbers_are_taken_out() {
        let (o, n) = strip_line_numbers("12| fn a() {\n13|     x\n14| }", "12| fn a() {\n    y\n14| }").unwrap();
        assert_eq!((o.as_str(), n.as_str()), ("fn a() {\n    x\n}", "fn a() {\n    y\n}"));
        assert!(strip_line_numbers("a | b", "c").is_none());
        assert!(strip_line_numbers("12| a\nb", "c").is_none());
    }

    #[test]
    fn misses_are_explained() {
        let hay = "fn one() {}\nfn two() { body(); }\n";
        assert!(explain_miss(hay, "class Zebra extends Horse", "x", "a.rs").contains("Nothing in the file looks like it"));
        let msg = explain_miss(hay, "fn zwei() { body(1); }", "fn two() { body(); }", "a.rs");
        assert!(msg.contains("already contains new_text at line 2"), "{msg}");
    }

    #[test]
    fn left_out_code_is_noticed() {
        assert!(omission("fn a() {\n    // ... rest of the code ...\n}", "", "").is_some());
        assert!(omission("  # ... existing code ...\n", "", "").is_some());
        assert!(omission("// … phần còn lại giữ nguyên", "", "").is_some());
        assert!(omission("/* ... unchanged ... */", "", "").is_some());
        for gone in ["# existing code ...", "// The rest of the code...", "// rest of the UserService class ...", "<!-- remaining sections unchanged ... -->", "// keep the existing methods as is...", "{/* Phần còn lại của file giữ nguyên… */}", "# Giữ nguyên các hàm khác ...", "// ... omitted for brevity"] {
            assert!(omission(gone, "", "").is_some(), "{gone}");
        }
        // More than one of what is left out, and what it belongs to.
        for gone in [
            "// existing imports...",
            "# existing methods ...",
            "/* existing contents ... */",
            "<!-- rest of the HTML ... -->",
            "/* rest of the CSS ... */",
            "// rest of your code ...",
            "# rest of the config ...",
            "// remaining routes ...",
            "// Rest of the routes stay the same ...",
            "{/* remaining menu items ... */}",
            "<!-- Rest of the order form… -->",
            "# remaining test cases ...",
            "# Phần còn lại của chương trình giữ nguyên ...",
            "<!-- Phần còn lại của trang giữ nguyên ... -->",
            "// giữ nguyên các route cũ...",
        ] {
            assert!(omission(gone, "", "").is_some(), "{gone}");
        }
        for meant in [
            "- Không đổi trả hàng giảm giá, hàng khuyến mãi...",
            "* Giữ nguyên giá cho khách quen…",
            "* Không đổi trả...",
            "- Giữ nguyên...",
            "// Keep the socket open while typing...",
            "// Keep the button disabled...",
            "// Giữ nguyên giá gốc...",
            "// remaining = total - used...",
            "// Remaining tries: three...",
            "// Existing code calls this with null, so it may be empty...",
            "# Remaining stock: 12, 7, 3...",
            "# The rest of the day...",
            "## Phần còn lại của tháng 12…",
        ] {
            assert!(omission(meant, "", "").is_none(), "{meant}");
        }
        for fine in ["print(\"loading the rest of it...\")", "let rest = [...existing code];", "// see the docs...", "const a = {...rest};", "# the remaining files", "# wait for the remaining tasks..."] {
            assert!(omission(fine, "", "").is_none(), "{fine}");
        }
        // Text the file has already may stay.
        assert!(omission("// ... rest of the code", "", "x\n// ... rest of the code\n").is_none());
    }

    #[test]
    fn diff_ops_put_removals_first() {
        let ops = line_ops(&["a", "b", "c"], &["a", "x", "c"]);
        assert_eq!(ops, [(' ', "a"), ('-', "b"), ('+', "x"), (' ', "c")]);
    }
}
