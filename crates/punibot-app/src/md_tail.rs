//! Keeps a streaming answer's markdown steady.
//!
//! While an answer streams in, the visible text is a prefix of the final
//! markdown, cut at a word boundary. Half-written markup would show its raw
//! markers and then reflow when the closer arrives. `steady` closes what is
//! still open, or holds a half-made part back, in the last block only, the
//! way Vercel's `remend` and Codex's stream holdback do.

use std::borrow::Cow;
use std::ops::Range;

/// Prepares a streamed markdown prefix for rendering.
///
/// Only the last block (the text after the last blank line outside a code
/// fence) changes. Returns `Cow::Borrowed` exactly when nothing changed.
#[must_use]
pub fn steady(prefix: &str) -> Cow<'_, str> {
    let (start, fence) = last_block(prefix);
    if let Some(fence) = fence {
        return in_fence(prefix, &fence);
    }
    let block = &prefix[start..];
    let fixed = fix_block(block);
    if fixed == block {
        Cow::Borrowed(prefix)
    } else {
        Cow::Owned(format!("{}{fixed}", &prefix[..start]))
    }
}

/// A code fence still open at the end of the text.
pub(crate) struct Fence {
    pub ch: char,
    pub len: usize,
    /// Where the opener line starts.
    pub start: usize,
    /// The opener is the last line, with no line break after it.
    pub alone: bool,
}

/// One line: where it starts, its text without the line break, where the
/// next one starts, and whether a line break followed.
pub(crate) struct Line<'a> {
    pub start: usize,
    pub text: &'a str,
    next: usize,
    ended: bool,
}

pub(crate) fn lines(s: &str) -> impl Iterator<Item = Line<'_>> {
    let mut start = 0;
    s.split_inclusive('\n').map(move |raw| {
        let line = Line {
            start,
            text: raw.trim_end_matches(['\n', '\r']),
            next: start + raw.len(),
            ended: raw.ends_with('\n'),
        };
        start += raw.len();
        line
    })
}

/// Where the last block starts, and the fence open at the end, if any.
fn last_block(text: &str) -> (usize, Option<Fence>) {
    let mut start = 0;
    let mut fence: Option<Fence> = None;
    for line in lines(text) {
        match &fence {
            Some(open) => {
                if closes_fence(line.text, open) {
                    fence = None;
                    start = line.next;
                }
            }
            None => {
                if let Some((ch, len)) = opens_fence(line.text) {
                    fence = Some(Fence { ch, len, start: line.start, alone: !line.ended });
                } else if line.ended && line.text.trim().is_empty() {
                    start = line.next;
                }
            }
        }
    }
    (start, fence)
}

// Indentation is not checked, so fences inside list items count too.
pub(crate) fn opens_fence(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start_matches([' ', '\t']);
    let ch = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = t.len() - t.trim_start_matches(ch).len();
    (len >= 3 && !(ch == '`' && t[len..].contains('`'))).then_some((ch, len))
}

pub(crate) fn closes_fence(line: &str, fence: &Fence) -> bool {
    let t = line.trim_start_matches([' ', '\t']);
    let len = t.len() - t.trim_start_matches(fence.ch).len();
    len >= fence.len && t[len..].trim().is_empty()
}

/// Rule 2: an open fence already renders as a code block.
fn in_fence<'a>(text: &'a str, fence: &Fence) -> Cow<'a, str> {
    // Only the opener so far, its language name maybe still growing.
    if fence.alone {
        return Cow::Owned(steady(&text[..fence.start]).into_owned());
    }
    // The start of a closer for a longer fence would show as a code line.
    let last = text.rfind('\n').map_or(0, |i| i + 1);
    let tail = text[last..].trim();
    if !tail.is_empty() && tail.len() < fence.len && tail.chars().all(|c| c == fence.ch) {
        return Cow::Owned(text[..last].to_string());
    }
    Cow::Borrowed(text)
}

fn fix_block(block: &str) -> String {
    let mut s = block.to_string();
    // Every round that cuts makes the text shorter, so this ends.
    loop {
        hold_table(&mut s);
        drop_marker_words(&mut s);
        drop_bare_marker(&mut s);
        let found = scan_inline(&s);
        if !found.cuts.is_empty() {
            apply_cuts(&mut s, found.cuts);
            continue;
        }
        if !found.closers.is_empty() {
            s.truncate(s.trim_end().len());
            s.push_str(&found.closers);
        }
        return s;
    }
}

/// Rule 5: a table shows only once its delimiter row has come.
fn hold_table(s: &mut String) {
    let rows: Vec<Line> = lines(s).collect();
    let first = rows.iter().rposition(|l| !is_pipe_row(l.text)).map_or(0, |i| i + 1);
    let run = &rows[first..];
    if run.is_empty() {
        return;
    }
    // A finished delimiter row counts; a half one once it has every column.
    let shown = (1..run.len()).any(|j| {
        is_delimiter_row(run[j].text)
            && (run[j].ended || cells(run[j].text) >= cells(run[j - 1].text))
    });
    if !shown {
        let cut = run[0].start;
        s.truncate(cut);
    }
}

fn is_pipe_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

fn row_inner(line: &str) -> &str {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    t.strip_suffix('|').unwrap_or(t)
}

pub(crate) fn is_delimiter_row(line: &str) -> bool {
    let inner = row_inner(line);
    !inner.trim().is_empty()
        && inner.split('|').all(|cell| {
            let c = cell.trim();
            let c = c.strip_prefix(':').unwrap_or(c);
            let c = c.strip_suffix(':').unwrap_or(c);
            !c.is_empty() && c.bytes().all(|b| b == b'-')
        })
}

pub(crate) fn cells(line: &str) -> usize {
    let mut n = 1;
    let mut escaped = false;
    for b in row_inner(line).bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'|' => n += 1,
            _ => {}
        }
    }
    n
}

/// A last word made only of markers (`**`, `` ` ``, `~~`, `[`, `![` …)
/// shows nothing yet but the raw markers: drop it.
fn drop_marker_words(s: &mut String) {
    while !s.ends_with('\n') {
        let line = s.rfind('\n').map_or(0, |i| i + 1);
        let t = s[line..].trim_end();
        let word_at = t
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        let word = &t[word_at..];
        let markers = word.chars().all(|c| "*_~`[!".contains(c)) && word.chars().any(|c| c != '!');
        if word.is_empty() || !markers {
            return;
        }
        let keep = line + t[..word_at].trim_end().len();
        s.truncate(keep);
    }
}

/// Rule 6: a last line that is only `#`, `-`, `*`, `+`, `1.`, `>` or `|`
/// would flash as an empty heading, item, quote or table row.
fn drop_bare_marker(s: &mut String) {
    if s.ends_with('\n') {
        return;
    }
    let line = s.rfind('\n').map_or(0, |i| i + 1);
    if is_bare_marker(s[line..].trim()) {
        s.truncate(line);
    }
}

fn is_bare_marker(t: &str) -> bool {
    let b = t.as_bytes();
    match b {
        [] => false,
        [b'-' | b'*' | b'+' | b'>' | b'|'] => true,
        _ if b.len() <= 6 && b.iter().all(|&c| c == b'#') => true,
        [digits @ .., b'.' | b')'] => {
            (1..=9).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

fn apply_cuts(s: &mut String, mut cuts: Vec<Range<usize>>) {
    cuts.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    for r in cuts {
        if r.start > at {
            out.push_str(&s[at..r.start]);
        }
        at = at.max(r.end);
    }
    out.push_str(&s[at..]);
    out.truncate(out.trim_end_matches([' ', '\t']).len());
    *s = out;
}

/// What the inline scan found in the block.
struct Found {
    /// Byte ranges to remove; the block is looked at again afterwards.
    cuts: Vec<Range<usize>>,
    /// Closers for what is still open, innermost first.
    closers: String,
}

impl Found {
    fn cut(range: Range<usize>) -> Found {
        Found { cuts: vec![range], closers: String::new() }
    }
}

/// An emphasis or strikethrough opener still waiting for its closer.
struct Delim {
    ch: char,
    /// Markers not matched yet.
    len: usize,
    /// Length of the whole run, for CommonMark's rule of three.
    run: usize,
    can_close: bool,
    /// Looks like real emphasis, so a closer is safe to add.
    closable: bool,
}

/// An open `[`, or `![` with `bang` at the `!`.
struct Bracket {
    at: usize,
    bang: Option<usize>,
    /// Openers below this bracket; a finished link drops the ones inside it.
    depth: usize,
}

/// Inline state of the current paragraph, heading, item or table cell.
#[derive(Default)]
struct Inline {
    delims: Vec<Delim>,
    brackets: Vec<Bracket>,
    /// Start and length of the backtick run of an open code span.
    code: Option<(usize, usize)>,
}

/// Rules 3 and 4 over the block, one line at a time; a new heading, list
/// item, quote or table cell starts fresh.
fn scan_inline(s: &str) -> Found {
    let b = s.as_bytes();
    let mut st = Inline::default();
    let mut quoted_before = false;
    for line in lines(s) {
        let text = line.text;
        let mut i = text.len() - text.trim_start_matches([' ', '\t']).len();
        let quoted = text[i..].starts_with('>');
        if quoted {
            if !quoted_before {
                st = Inline::default();
            }
            i = text.len() - text.trim_start_matches(['>', ' ', '\t']).len();
        }
        quoted_before = quoted;
        let heading = heading_marker(&text[i..]);
        if let Some(n) = heading {
            st = Inline::default();
            i += n;
        } else if is_rule_line(&text[i..]) {
            st = Inline::default();
            continue;
        } else {
            let at = i;
            while let Some(n) = list_marker(&text[i..]) {
                i += n;
            }
            if i > at || text[i..].starts_with('|') {
                st = Inline::default();
            }
        }
        let table = text[i..].starts_with('|');
        let end = line.start + text.len();
        let mut p = line.start + i;
        while p < end {
            let c = b[p];
            if table && c == b'\\' && b.get(p + 1) == Some(&b'|') {
                p += 2;
                continue;
            }
            if table && c == b'|' {
                st = Inline::default();
                p += 1;
                continue;
            }
            if let Some((_, open)) = st.code {
                if c == b'`' {
                    let n = run_len(b, p, end);
                    if n == open {
                        st.code = None;
                    }
                    p += n;
                } else {
                    p += char_len(s, p);
                }
                continue;
            }
            match c {
                b'\\' => p += 1 + if p + 1 < end { char_len(s, p + 1) } else { 0 },
                b'`' => {
                    let n = run_len(b, p, end);
                    st.code = Some((p, n));
                    p += n;
                }
                b'*' | b'_' | b'~' => {
                    let n = run_len(b, p, end);
                    st.delim(s, p, n);
                    p += n;
                }
                b'!' if b.get(p + 1) == Some(&b'[') => {
                    let depth = st.delims.len();
                    st.brackets.push(Bracket { at: p + 1, bang: Some(p), depth });
                    p += 2;
                }
                b'[' => {
                    let depth = st.delims.len();
                    st.brackets.push(Bracket { at: p, bang: None, depth });
                    p += 1;
                }
                b']' => {
                    p += 1;
                    let Some(open) = st.brackets.pop() else { continue };
                    // `![alt]` at the very end is an image on its way.
                    if let Some(bang) = open.bang.filter(|_| p == s.len()) {
                        return Found::cut(bang..s.len());
                    }
                    if b.get(p) != Some(&b'(') {
                        continue;
                    }
                    match dest_end(b, p + 1, end) {
                        Some(q) => {
                            st.delims.truncate(open.depth);
                            p = q + 1;
                        }
                        // Still being written: keep a link's text, drop an image.
                        None if !line.ended => {
                            return match open.bang {
                                Some(bang) => Found::cut(bang..s.len()),
                                None => Found {
                                    cuts: vec![open.at..open.at + 1, p - 1..s.len()],
                                    closers: String::new(),
                                },
                            };
                        }
                        None => {}
                    }
                }
                b'<' => p = autolink_end(b, p, end).map_or(p + 1, |q| q + 1),
                b'h' | b'w' if !prev_char(s, p).is_some_and(char::is_alphanumeric) => {
                    p = bare_url_end(s, p, end).unwrap_or(p + 1);
                }
                _ => p += char_len(s, p),
            }
        }
        if heading.is_some() && line.ended {
            st = Inline::default();
        }
    }
    st.finish(s)
}

impl Inline {
    /// One run of `*`, `_` or `~`, after CommonMark's flanking rules.
    fn delim(&mut self, s: &str, p: usize, n: usize) {
        let ch = char::from(s.as_bytes()[p]);
        if ch == '~' && n != 2 {
            return;
        }
        let prev = prev_char(s, p);
        let next = s[p + n..].chars().next();
        let left = !is_space(next) && (!is_punct(next) || is_space(prev) || is_punct(prev));
        let right = !is_space(prev) && (!is_punct(prev) || is_space(next) || is_punct(next));
        let (can_open, can_close) = if ch == '_' {
            (left && (!right || is_punct(prev)), right && (!left || is_punct(next)))
        } else {
            (left, right)
        };
        let mut len = n;
        while can_close && len > 0 {
            let Some(k) = self.delims.iter().rposition(|d| {
                let odd = (can_open || d.can_close)
                    && (d.run + n).is_multiple_of(3)
                    && !(d.run.is_multiple_of(3) && n.is_multiple_of(3));
                d.ch == ch && !odd
            }) else {
                break;
            };
            let used = if self.delims[k].len >= 2 && len >= 2 { 2 } else { 1 };
            self.delims[k].len -= used;
            len -= used;
            self.delims.truncate(if self.delims[k].len == 0 { k } else { k + 1 });
        }
        if can_open && len > 0 {
            // Globs (`*.rs`, `**/`), pointers and sums are not emphasis.
            let closable = !next.is_some_and(|c| ".,;:/=)]}>|+^%&?".contains(c))
                && ((ch == '*' && n >= 2) || !prev.is_some_and(|c| c.is_ascii_alphanumeric()));
            self.delims.push(Delim { ch, len, run: n, can_close, closable });
        }
    }

    fn finish(self, s: &str) -> Found {
        let mut cuts = Vec::new();
        if let Some((at, open)) = self.code {
            if s[at + open..].trim().is_empty() {
                cuts.push(at..s.len());
            }
        }
        for b in &self.brackets {
            match b.bang {
                Some(bang) => cuts.push(bang..s.len()),
                // `[text` shows `text`; `list[0` stays as it is.
                None if !prev_char(s, b.at).is_some_and(char::is_alphanumeric) => {
                    cuts.push(b.at..b.at + 1);
                }
                None => {}
            }
        }
        if !cuts.is_empty() {
            return Found { cuts, closers: String::new() };
        }
        let mut closers = String::new();
        if let Some((_, open)) = self.code {
            // A backtick right before the closer would join its run.
            if s.trim_end().ends_with('`') {
                closers.push(' ');
            }
            closers.push_str(&"`".repeat(open));
        }
        // An opener left open would catch a closer meant for one below it.
        for d in self.delims.iter().rev().take_while(|d| d.closable) {
            closers.extend(std::iter::repeat_n(d.ch, d.len));
        }
        // A half-typed `~~` closer (`~~old~`) would join the added one.
        let text = s.trim_end();
        if closers.starts_with('~') && text.ends_with('~') {
            cuts.push(text.trim_end_matches('~').len()..s.len());
            closers.clear();
        }
        Found { cuts, closers }
    }
}

/// End of a link destination: the `)` that closes it, if it has come.
pub(crate) fn dest_end(b: &[u8], mut q: usize, end: usize) -> Option<usize> {
    let mut depth = 0usize;
    while q < end {
        match b[q] {
            b'\\' => q += 1,
            b'(' => depth += 1,
            b')' if depth == 0 => return Some(q),
            b')' => depth -= 1,
            b'"' => q += 1 + b[q + 1..end].iter().position(|&c| c == b'"')?,
            _ => {}
        }
        q += 1;
    }
    None
}

/// `<scheme:…>` or `<name@host>`: markers inside it are not markers.
pub(crate) fn autolink_end(b: &[u8], p: usize, end: usize) -> Option<usize> {
    let close = p + 1 + b[p + 1..end].iter().position(|&c| c == b'>')?;
    let inner = &b[p + 1..close];
    let ok = inner.first().is_some_and(u8::is_ascii_alphabetic)
        && inner.iter().any(|&c| c == b':' || c == b'@')
        && !inner.iter().any(|&c| c.is_ascii_whitespace() || c == b'<');
    ok.then_some(close)
}

/// A bare URL (`https://x.com/_next`); trailing punctuation and markers
/// stay outside it, as in GFM.
pub(crate) fn bare_url_end(s: &str, p: usize, end: usize) -> Option<usize> {
    let rest = &s[p..end];
    if !["https://", "http://", "www."].iter().any(|k| rest.starts_with(k)) {
        return None;
    }
    let mut e = p + rest
        .find(|c: char| c.is_whitespace() || "<>`|[]".contains(c))
        .unwrap_or(rest.len());
    while s[p..e].ends_with(|c: char| "?!.,:;*_~'\")".contains(c)) {
        e -= 1;
    }
    (e > p).then_some(e)
}

/// `## ` → the length up to the heading's text.
fn heading_marker(t: &str) -> Option<usize> {
    let n = t.bytes().take_while(|&c| c == b'#').count();
    if !(1..=6).contains(&n) {
        return None;
    }
    let rest = &t[n..];
    let after = rest.trim_start_matches([' ', '\t']);
    (rest.is_empty() || after.len() < rest.len()).then_some(t.len() - after.len())
}

/// `- `, `* `, `+ `, `1. `, `1) ` → the length up to the item's text.
pub(crate) fn list_marker(t: &str) -> Option<usize> {
    let b = t.as_bytes();
    let m = match b.first()? {
        b'-' | b'*' | b'+' => 1,
        b'0'..=b'9' => {
            let d = b.iter().take_while(|c| c.is_ascii_digit()).count();
            if d > 9 || !matches!(b.get(d), Some(b'.' | b')')) {
                return None;
            }
            d + 1
        }
        _ => return None,
    };
    let rest = &t[m..];
    let after = rest.trim_start_matches([' ', '\t']);
    (rest.is_empty() || after.len() < rest.len()).then_some(t.len() - after.len())
}

/// A thematic break or setext underline: the paragraph above has ended.
pub(crate) fn is_rule_line(t: &str) -> bool {
    let t = t.trim();
    let Some(&first) = t.as_bytes().first() else { return false };
    let same = t.bytes().all(|c| c == first || c == b' ' || c == b'\t');
    let count = t.bytes().filter(|&c| c == first).count();
    same && match first {
        b'-' | b'=' => true,
        b'*' | b'_' => count >= 3,
        _ => false,
    }
}

pub(crate) fn run_len(b: &[u8], p: usize, end: usize) -> usize {
    b[p..end].iter().take_while(|&&c| c == b[p]).count()
}

fn char_len(s: &str, p: usize) -> usize {
    s[p..].chars().next().map_or(1, char::len_utf8)
}

fn prev_char(s: &str, p: usize) -> Option<char> {
    s[..p].chars().next_back()
}

/// The start and end of the text count as whitespace.
fn is_space(c: Option<char>) -> bool {
    c.is_none_or(char::is_whitespace)
}

fn is_punct(c: Option<char>) -> bool {
    c.is_some_and(|c| {
        c.is_ascii_punctuation()
            || (!c.is_ascii()
                && !c.is_alphanumeric()
                && !c.is_whitespace()
                // Combining accents belong to the letter before them.
                && !('\u{300}'..='\u{36f}').contains(&c))
    })
}

#[cfg(test)]
mod tests {
    use super::steady;
    use std::borrow::Cow;

    fn st(s: &str) -> String {
        steady(s).into_owned()
    }

    #[track_caller]
    fn unchanged(s: &str) {
        let out = steady(s);
        assert!(matches!(out, Cow::Borrowed(t) if t == s), "changed: {s:?} -> {out:?}");
    }

    #[test]
    fn closes_bold() {
        assert_eq!(st("Hello **world"), "Hello **world**");
        assert_eq!(st("**a b c"), "**a b c**");
        assert_eq!(st("__bold text"), "__bold text__");
        assert_eq!(st("**Note:** this is **very"), "**Note:** this is **very**");
    }

    #[test]
    fn closes_italic_and_strikethrough() {
        assert_eq!(st("*it"), "*it*");
        assert_eq!(st("say _a b"), "say _a b_");
        assert_eq!(st("~~old text"), "~~old text~~");
        assert_eq!(st("~~old text~"), "~~old text~~");
        assert_eq!(st("~~gạch bỏ~"), "~~gạch bỏ~~");
        assert_eq!(st("(*see the"), "(*see the*");
    }

    #[test]
    fn nested_closers_in_reverse_order() {
        assert_eq!(st("**bold *it"), "**bold *it***");
        assert_eq!(st("*it **bold"), "*it **bold***");
        assert_eq!(st("***both"), "***both***");
        assert_eq!(st("__a *b"), "__a *b*__");
        assert_eq!(st("*a __b"), "*a __b__*");
        assert_eq!(st("~~old **new"), "~~old **new**~~");
        assert_eq!(st("**b `code"), "**b `code`**");
        assert_eq!(st("**a **b"), "**a **b****");
    }

    #[test]
    fn closed_markers_are_left_alone() {
        unchanged("**a** and *b* and ~~c~~ and `d` and ***e***");
        unchanged("**Note:** fine.");
    }

    #[test]
    fn inline_code_hides_markers() {
        unchanged("Use `a * b` and `**p` and `_x`");
        assert_eq!(st("Run `ls *.rs"), "Run `ls *.rs`");
        assert_eq!(st("Run `a**b [c](d"), "Run `a**b [c](d`");
        assert_eq!(st("**x `a*b` *y"), "**x `a*b` *y***");
    }

    #[test]
    fn backtick_runs() {
        assert_eq!(st("a `code"), "a `code`");
        assert_eq!(st("``a ` b"), "``a ` b``");
        // A lone backtick word is dropped first.
        assert_eq!(st("``a `"), "``a``");
        // One that ends the text must not join the closer's run.
        assert_eq!(st("``a`"), "``a` ``");
        assert_eq!(st("value x`"), "value x");
        unchanged("``a ` b``");
    }

    #[test]
    fn snake_case_is_not_emphasis() {
        unchanged("call snake_case_name now");
        unchanged("my_var");
        unchanged("__init__ and file_name.py");
        unchanged("x_1 + y_2");
    }

    #[test]
    fn list_bullets_are_not_emphasis() {
        unchanged("* item");
        unchanged("* item\n* second\n  * nested");
        unchanged("- [ ] task\n- [x] done");
        assert_eq!(st("* item and *more"), "* item and *more*");
        assert_eq!(st("- **Note:** fine\n- **next"), "- **Note:** fine\n- **next**");
        assert_eq!(st("- **a\n- *b"), "- **a\n- *b*");
    }

    #[test]
    fn markers_that_are_not_emphasis() {
        unchanged("match *.rs files");
        unchanged("glob **/*.rs here");
        unchanged("2*3 = 6");
        unchanged("a * b");
        unchanged("about ~5 minutes");
        unchanged("Price \\*not");
        unchanged("Footnote* here");
    }

    #[test]
    fn trailing_marker_words_are_dropped() {
        assert_eq!(st("Hello *"), "Hello");
        assert_eq!(st("Hello **"), "Hello");
        assert_eq!(st("Hello ** *"), "Hello");
        assert_eq!(st("Run ``"), "Run");
        assert_eq!(st("see ["), "see");
        assert_eq!(st("see !["), "see");
        assert_eq!(st("**a *"), "**a**");
        unchanged("Wow !");
    }

    #[test]
    fn no_closer_after_whitespace() {
        assert_eq!(st("**bold  "), "**bold**");
        assert_eq!(st("*a \t"), "*a*");
        assert_eq!(st("**bold\n"), "**bold**");
        assert_eq!(st("**bold\r\n"), "**bold**");
        unchanged("plain  ");
    }

    #[test]
    fn half_links_keep_their_text() {
        assert_eq!(st("See [the docs](https://exa"), "See the docs");
        assert_eq!(st("See [the docs]("), "See the docs");
        assert_eq!(st("[unfinished text"), "unfinished text");
        assert_eq!(st("A [b [c](x"), "A b c");
        assert_eq!(st("**see [docs](https://a.b"), "**see docs**");
        assert_eq!(st("[**bold](htt"), "**bold**");
        assert_eq!(st("[w](https://x.com/a_(b"), "w");
        assert_eq!(st("[w](https://x.com \"a title"), "w");
        unchanged("See [docs](https://a.b/c_d) now");
        unchanged("[w](https://en.wikipedia.org/wiki/Rust_(lang)) ok");
        unchanged("[1] and list[0");
        unchanged("[text]");
    }

    #[test]
    fn half_images_are_dropped() {
        assert_eq!(st("Look ![a cat](https://img"), "Look");
        assert_eq!(st("Look ![a cat"), "Look");
        assert_eq!(st("Look ![a cat]"), "Look");
        unchanged("Look [a cat]");
        assert_eq!(st("![alt"), "");
        assert_eq!(st("- a\n- ![x](y"), "- a\n");
        unchanged("![cat](c.png) done");
    }

    #[test]
    fn table_waits_for_its_delimiter_row() {
        assert_eq!(st("Data:\n\n| a | b |"), "Data:\n\n");
        assert_eq!(st("Data:\n| a | b |\n"), "Data:\n");
        assert_eq!(st("| a | b |\n|---|"), "");
        assert_eq!(st("| a | b |\n|---| :"), "");
        assert_eq!(st("Intro **x\n| a"), "Intro **x**");
        unchanged("| a | b |\n|---|-");
        unchanged("| a | b |\n|---|---|");
        unchanged("| a | b |\n|:--|--:|\n| 1 | 2");
        // A finished delimiter row shows the table even if a column is missing.
        unchanged("| a | b |\n|---|\n| 1 | 2");
    }

    #[test]
    fn table_held_back_then_shown() {
        let doc = "Bảng:\n\n| Tên | Tuổi |\n|---|---|\n| An | 20 |\n";
        let mut seen_table = false;
        for (i, _) in doc.char_indices().chain([(doc.len(), ' ')]) {
            let out = st(&doc[..i]);
            let shown = out.contains("| Tên");
            assert_eq!(shown, doc[..i].contains("|---|-"), "at {i}: {out:?}");
            seen_table |= shown;
        }
        assert!(seen_table);
    }

    #[test]
    fn table_cells_close_on_their_own() {
        let head = "| a | b |\n|---|---|\n";
        assert_eq!(st(&format!("{head}| 1 | **x")), format!("{head}| 1 | **x**"));
        unchanged(&format!("{head}| **x | y"));
        assert_eq!(st(&format!("{head}| 1 |\n|")), format!("{head}| 1 |\n"));
    }

    #[test]
    fn open_fence_is_unchanged() {
        unchanged("Text\n\n```rust\nlet x = *p;\nlet y = **q");
        unchanged("~~~\n**a [b](c");
        unchanged("```rust\n");
        unchanged("1. Run:\n   ```sh\n   ls *_");
        unchanged("````md\n```py\nx\n```\n**y");
    }

    #[test]
    fn partial_fence_is_dropped() {
        assert_eq!(st("Here:\n```ru"), "Here:\n");
        assert_eq!(st("Here:\n```"), "Here:\n");
        assert_eq!(st("Here:\n``"), "Here:\n");
        assert_eq!(st("Here:\n~~"), "Here:\n");
        assert_eq!(st("``"), "");
        assert_eq!(st("```"), "");
        assert_eq!(st("Done:\n\n```\nx\n```\n\n```py"), "Done:\n\n```\nx\n```\n\n");
        // The start of a closer for a four-backtick fence.
        assert_eq!(st("````\ncode\n``"), "````\ncode\n");
    }

    #[test]
    fn text_after_a_closed_fence() {
        assert_eq!(st("```\nx *\n```\n**after"), "```\nx *\n```\n**after**");
        unchanged("```\n**x\n```");
        unchanged("```\n**x\n\n*y\n```\n\ndone");
    }

    #[test]
    fn bare_marker_line_is_dropped() {
        assert_eq!(st("Steps:\n-"), "Steps:\n");
        assert_eq!(st("Steps:\n- "), "Steps:\n");
        assert_eq!(st("Steps:\n  *"), "Steps:\n");
        assert_eq!(st("Intro\n##"), "Intro\n");
        assert_eq!(st("List:\n1."), "List:\n");
        assert_eq!(st("List:\n12)"), "List:\n");
        assert_eq!(st("- a\n- **"), "- a\n");
        assert_eq!(st("> "), "");
        assert_eq!(st("#"), "");
        unchanged("Title\n-\n");
        unchanged("#hashtag");
        unchanged("1.5 kg");
        unchanged("####### seven");
    }

    #[test]
    fn only_the_last_block_changes() {
        unchanged("**open\n\nNew para");
        assert_eq!(st("**open\n\n*b"), "**open\n\n*b*");
        assert_eq!(st("| a |\n\nText"), "| a |\n\nText");
        unchanged("[half\n\ndone");
    }

    #[test]
    fn headings_and_items_close_on_their_own() {
        assert_eq!(st("# Title *x\nBody **b"), "# Title *x\nBody **b**");
        assert_eq!(st("## **Title"), "## **Title**");
        assert_eq!(st("> **quoted"), "> **quoted**");
        assert_eq!(st("Para *a\n***\nNext **b"), "Para *a\n***\nNext **b**");
    }

    #[test]
    fn urls_keep_their_underscores() {
        unchanged("See https://x.com/_next/data and more");
        unchanged("<https://x.com/_a> ok");
        assert_eq!(st("**https://x.com/a_b"), "**https://x.com/a_b**");
    }

    #[test]
    fn nothing_to_do_is_borrowed() {
        unchanged("");
        unchanged("Hello world");
        unchanged("Line one\nline two");
        unchanged(DOC);
    }

    #[test]
    fn vietnamese_text() {
        assert_eq!(st("Xin chào **thế giới"), "Xin chào **thế giới**");
        assert_eq!(st("Đây là *nghiêng đó"), "Đây là *nghiêng đó*");
        assert_eq!(st("Gạch ~~bỏ đi"), "Gạch ~~bỏ đi~~");
        assert_eq!(st("**Đậm** và __gạch_dưới"), "**Đậm** và __gạch_dưới__");
        assert_eq!(st("Xem [tài liệu hướng dẫn](https://ví-dụ"), "Xem tài liệu hướng dẫn");
        assert_eq!(st("Ảnh ![mèo con](https://ả"), "Ảnh");
        assert_eq!(st("Mã `cấu_hình"), "Mã `cấu_hình`");
        assert_eq!(st("Tuyệt vời *"), "Tuyệt vời");
        assert_eq!(st("Ồ ~~"), "Ồ");
        assert_eq!(st("| Tên | Tuổi |"), "");
        assert_eq!(st("Đề mục\n##"), "Đề mục\n");
        assert_eq!(st("**Chú ý:**  "), "**Chú ý:**  ");
        unchanged("Tên_biến_dài và **đậm** rồi");
        // Decomposed accents (NFD) still close.
        assert_eq!(st("**be\u{301}"), "**be\u{301}**");
    }

    const DOC: &str = r##"# Kế hoạch **dự án**

Đây là đoạn văn với **chữ đậm**, *chữ nghiêng*, ~~gạch bỏ~~ và `mã_nguồn *x*`.
Xem [tài liệu](https://example.com/docs_(v2)) hoặc ![ảnh](https://img.example/a_b.png).

- **Bước 1:** cài đặt `cargo`
- *Bước 2:* chạy lệnh
  1. con một
  2. con __hai__

| Tên | Giá trị |
|:---|---:|
| **a** | `1` |
| b | *3* |

```rust
fn main() { let x = **p; }
```

> Trích dẫn **quan trọng** ở đây.

Kết thúc với snake_case_name và https://x.com/_next/a.
"##;

    #[test]
    fn every_prefix_is_safe_and_stable() {
        for (i, _) in DOC.char_indices().chain([(DOC.len(), ' ')]) {
            let once = steady(&DOC[..i]);
            let twice = steady(&once);
            assert_eq!(once, twice, "not stable at byte {i}");
            assert!(matches!(twice, Cow::Borrowed(_)), "second pass changed at byte {i}");
        }
    }
}
