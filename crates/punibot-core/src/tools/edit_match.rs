//! Finding the text an edit means to replace (`edit_file`, `apply_patch`).
//!
//! Models copy `old_text` almost right: other line endings, lost trailing
//! spaces, ASCII quotes for typographic ones, shifted indentation, `\n`
//! written out, line numbers left in, or one context line remembered wrong.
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

/// How the text was found, from strict to loose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Exact,
    LineEndings,
    Punctuation,
    TrailingSpace,
    Indentation,
    Spacing,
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
            How::TrailingSpace => "matched ignoring trailing spaces",
            How::Indentation => "matched with different indentation; new_text was re-indented to fit the file",
            How::Spacing => "matched ignoring spacing inside lines",
            How::Escapes => "old_text had written-out escapes (\\n, \\\"); they were read as the real characters",
            How::Hunks => "some context lines in old_text differ from the file; only your changed lines were applied and the file's own context was kept",
        })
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

fn plain(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.chars().map(plain_char).collect())
    }
}

/// `hay` with LF line breaks (and plain punctuation), plus for every byte of
/// the result where its character starts in `hay`.
fn normalized(hay: &str, punctuation: bool) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(hay.len());
    let mut map = Vec::with_capacity(hay.len() + 1);
    let bytes = hay.as_bytes();
    for (i, c) in hay.char_indices() {
        if c == '\r' && bytes.get(i + 1) == Some(&b'\n') {
            continue;
        }
        let m = if punctuation { plain_char(c) } else { c };
        for _ in 0..m.len_utf8() {
            map.push(i);
        }
        out.push(m);
    }
    map.push(hay.len());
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

/// Substring search that ignores the kind of line break (and, if asked,
/// typographic punctuation). Text `old` and `new` share at either end is left
/// as the file has it.
fn find_normalized(hay: &str, old: &str, new: &str, punctuation: bool, eol: &str) -> Vec<Place> {
    let (h, map) = normalized(hay, punctuation);
    let old_lf = old.replace("\r\n", "\n");
    let needle = if punctuation { plain(&old_lf).into_owned() } else { old_lf };
    let new_lf = new.replace("\r\n", "\n");
    if needle.is_empty() {
        return Vec::new();
    }
    let compare = if punctuation { plain(&new_lf).into_owned() } else { new_lf.clone() };
    // The shared ends, measured on texts where both sides are normalized alike.
    let pre = common_prefix(&needle, &compare);
    let suf = common_suffix(&needle[pre..], &compare[pre..]);
    // `compare` and `new_lf` differ only in characters of other byte lengths.
    let skip_chars = compare[..pre].chars().count();
    let tail_chars = compare[compare.len() - suf..].chars().count();
    let total = new_lf.chars().count();
    let middle: String = new_lf.chars().skip(skip_chars).take(total - skip_chars - tail_chars).collect();
    let middle = with_line_breaks(&middle, eol);
    h.match_indices(&needle)
        .map(|(a, m)| {
            let b = a + m.len();
            let char_end = |pos: usize| -> usize {
                if pos == 0 {
                    return map[0];
                }
                let at = map[pos - 1];
                at + hay[at..].chars().next().map(char::len_utf8).unwrap_or(0)
            };
            // A break at the edge takes its CR along.
            let edge = |at: usize| if hay.as_bytes().get(at) == Some(&b'\n') && at > 0 && hay.as_bytes()[at - 1] == b'\r' { at - 1 } else { at };
            let (from, to) = (a + pre, b - suf);
            let start = edge(map[from]);
            let end = if to > from { char_end(to) } else { start };
            Place { edits: vec![(start, end.max(start), middle.clone())], first_line: line_of(hay, edge(map[a])), last_line: line_of(hay, char_end(b).saturating_sub(1)) }
        })
        .collect()
}

// --------------------------------------------------------------- line diff

/// `(op, line)`: ' ' in both, '-' only in `a`, '+' only in `b`; removals first.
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
    if am.len() * bm.len() <= 4_000_000 {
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

fn find_lines(hay_lines: &[Line], keys: &[String], e: &LineEdit, same: Same, eol: &str, from: usize) -> Vec<Place> {
    let want: Vec<String> = e.old.iter().map(|l| key(l, same)).collect();
    let n = want.len();
    if n == 0 || want.iter().all(String::is_empty) || hay_lines.len() < n {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut k = from;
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
            Shift::find(&pairs)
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
        let found = find_lines(hay_lines, &keys, &part, Same::Trimmed, eol, 0);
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
/// that differ in line breaks, punctuation and trailing spaces.
pub fn locate(hay: &str, old: &str, new: &str, all: bool) -> Option<Located> {
    if old.is_empty() {
        return None;
    }
    let eol = line_break(hay);
    // Text over several lines of a CRLF file goes through the normalized
    // search, which keeps CR and LF together at the edges.
    let literal = if old.contains('\n') && hay.contains("\r\n") { "" } else { old };
    let exact: Vec<Place> = hay
        .match_indices(literal)
        .filter(|_| !literal.is_empty())
        .map(|(a, m)| Place {
            edits: vec![(a, a + m.len(), if eol == "\r\n" || new.contains("\r\n") { with_line_breaks(new, eol) } else { new.to_string() })],
            first_line: line_of(hay, a),
            last_line: line_of(hay, (a + m.len()).saturating_sub(1)),
        })
        .collect();
    if !exact.is_empty() {
        return Some(Located { how: How::Exact, places: exact });
    }
    let places = find_normalized(hay, old, new, false, eol);
    if !places.is_empty() {
        return Some(Located { how: How::LineEndings, places });
    }
    let places = find_normalized(hay, old, new, true, eol);
    if !places.is_empty() {
        return Some(Located { how: How::Punctuation, places });
    }
    let hay_lines = lines_of(hay);
    let e = LineEdit::new(old, new);
    let lines_as = |same: Same| {
        let keys: Vec<String> = hay_lines.iter().map(|l| key(l.text, same)).collect();
        find_lines(&hay_lines, &keys, &e, same, eol, 0)
    };
    let places = lines_as(Same::TrailingSpace);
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
        for (same, how) in [(Same::Trimmed, How::Indentation), (Same::Collapsed, How::Spacing)] {
            let places = lines_as(same);
            if !places.is_empty() {
                return Some(Located { how, places });
            }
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

/// Which of several places is meant.
#[derive(Debug, Clone, Default)]
pub struct Pick {
    pub all: bool,
    /// 1-based.
    pub occurrence: Option<usize>,
    /// A 1-based line the match has to cover.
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
    pub how: How,
    /// With `Pick::after`: the lines of the places that would have fitted as well.
    pub others: Vec<usize>,
}

/// Replaces `old` with `new` in `hay`. The error says what to do about it.
pub fn edit_text(hay: &str, old: &str, new: &str, name: &str, pick: &Pick) -> Result<Edited, String> {
    let found = locate(hay, old, new, pick.all).or_else(|| {
        let (o, n) = strip_line_numbers(old, new)?;
        locate(hay, &o, &n, pick.all)
    });
    let Some(found) = found else { return Err(explain_miss(hay, old, new, name)) };
    let places = &found.places;
    let mut others = Vec::new();
    let lines = || places.iter().take(10).map(|p| p.first_line.to_string()).collect::<Vec<_>>().join(", ");
    let chosen: Vec<&Place> = if pick.all {
        places.iter().collect()
    } else if let Some(n) = pick.occurrence {
        match places.get(n.wrapping_sub(1)) {
            Some(p) => vec![p],
            None => return Err(format!("occurrence {n} requested but old_text appears {} time(s) in {name}", places.len())),
        }
    } else if let Some(line) = pick.line {
        let hits: Vec<&Place> = places.iter().filter(|p| p.first_line <= line && line <= p.last_line).collect();
        match hits.len() {
            1 => hits,
            0 => return Err(format!("no match of old_text covers line {line} of {name} (it is at line {})", lines())),
            n => return Err(format!("{n} matches of old_text cover line {line} of {name}")),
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
    } else if places.len() > 1 {
        return Err(format!(
            "old_text appears {} times in {name} (lines {}). Add surrounding lines to make it unique, or with edit_file pass occurrence, line_hint or replace_all=true.",
            places.len(),
            lines()
        ));
    } else {
        places.iter().collect()
    };
    if let Some(want) = pick.expected.filter(|w| *w != chosen.len()) {
        return Err(format!("expected {want} replacement(s) in {name} but {} would be made", chosen.len()));
    }
    Ok(Edited { text: apply(hay, &chosen), count: chosen.len(), first_line: chosen[0].first_line, last_line: chosen[0].last_line, how: found.how, others })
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
    let clip = |s: &str| if s.chars().count() > 240 { format!("{}…", s.chars().take(240).collect::<String>()) } else { s.to_string() };
    let shown = n.min(24);
    let mut rows = Vec::new();
    for j in 0..shown {
        rows.push(format!("{} {}| {}", if same[j] { ' ' } else { '!' }, k + j + 1, clip(hay_lines[k + j].text)));
    }
    if n > shown {
        rows.push(format!("  … {} more line(s)", n - shown));
    }
    msg.push_str(&format!(
        " The closest text is at lines {}-{} ({hits} of {n} lines are the same; '!' marks the ones that differ):\n{}\nCopy old_text from these lines, without the line numbers, and try again.",
        k + 1,
        k + n,
        rows.join("\n")
    ));
    msg
}

/// A line standing for code that was left out ("// ... rest of the code"),
/// which would be written into the file as it is.
pub fn omission(new: &str, old: &str, hay: &str) -> Option<String> {
    const PHRASES: &[&str] = &[
        "rest of", "remaining", "existing code", "existing content", "existing method", "existing function", "existing import", "unchanged", "same as before", "same as above", "previous code", "other code",
        "other methods", "other functions", "keep the", "omitted", "phần còn lại", "giữ nguyên", "như cũ", "các hàm khác", "không đổi",
    ];
    for line in new.lines() {
        let t = line.trim();
        if t.len() > 120 || !(t.contains("...") || t.contains('…')) {
            continue;
        }
        let body = t.trim_start_matches(['/', '#', '*', '-', '<', '!', ';', '(', '{', '%', ' ']);
        let marked = body.len() < t.len();
        let low = body.to_lowercase();
        // "// ... rest of the code" or "# existing code ...", not "# wait for the remaining tasks...".
        let stands_for = if body.starts_with("...") || body.starts_with('…') {
            PHRASES.iter().any(|p| low.contains(p))
        } else {
            PHRASES.iter().any(|p| low.trim_start_matches("the ").starts_with(p))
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
