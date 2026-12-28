//! The block between `---` lines at the top of SKILL.md, agent and rule files.
//!
//! It is called YAML, but what people write is often not valid YAML
//! (`description: Use when: …`, `globs: *.ts`, `argument-hint: [pr] [text]`),
//! and a skill must not disappear because of that. So this reads the part of
//! YAML such files use (scalars, `|` and `>` blocks, `[…]` and `{…}`, lists,
//! nested maps, comments), indented with blanks of any kind, takes what is
//! broken as plain text and skips what makes no sense. It never fails.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// Longest block that is still taken for front matter.
const MAX_HEAD: usize = 64 * 1024;
/// Lists in lists in lists: what is deeper is text.
const MAX_DEPTH: usize = 16;
/// Lines one quoted text or one `[…]` may go over.
const MAX_ROWS: usize = 200;
/// Files larger than this are not read.
const MAX_FILE: u64 = 1024 * 1024;

/// The fields of the front matter and the text after it. Without front matter
/// (or without its end mark) there are no fields and the text is returned whole.
pub fn split(text: &str) -> (Map<String, Value>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows = text.split_inclusive('\n');
    let mut at = 0;
    loop {
        let Some(row) = rows.next() else { return (Map::new(), text) };
        at += row.len();
        match mark(row) {
            "" => {}
            "---" => break,
            _ => return (Map::new(), text),
        }
    }
    let start = at;
    let mut lines: Vec<Line> = Vec::new();
    for row in rows {
        at += row.len();
        let raw = row.trim_end_matches(['\n', '\r']);
        if matches!(mark(raw), "---" | "...") {
            let empty = lines.iter().all(Line::is_idle);
            let fields = Parser { lines, at: 0 }.top();
            // Two rules with prose between them are not front matter.
            return if fields.is_empty() && !empty { (fields, text) } else { (fields, &text[at..]) };
        }
        if at - start > MAX_HEAD {
            break;
        }
        lines.push(Line::new(raw));
    }
    (Map::new(), text)
}

// ----------------------------------------------------------------- blanks

/// What nobody sees: a space without width, and the byte order mark, which
/// stands in the middle of a file that was put together from two.
fn is_unseen(c: char) -> bool {
    matches!(c, '\u{feff}' | '\u{200b}')
}

/// Every kind of blank, not only those YAML knows: web pages, word processors
/// and Chinese keyboards bring others.
fn is_blank(c: char) -> bool {
    c.is_whitespace() || is_unseen(c)
}

/// A row as it is compared with `---`: blanks behind it do not count, nor what
/// nobody sees in front of it.
fn mark(row: &str) -> &str {
    row.trim_start_matches(is_unseen).trim_end_matches(is_blank)
}

/// How far in a text stands. Blanks are one to three bytes long, so this never
/// says where to cut a line: `Line::start` does.
#[derive(Clone, Copy, Default)]
struct Indent {
    /// By looks: a full-width space takes two columns, a tab up to four.
    column: usize,
    /// By count: the blanks and dashes in front of it.
    blanks: usize,
}

impl Indent {
    /// Behind `lead`, the beginning of a line.
    fn behind(lead: &str) -> Self {
        lead.chars().fold(Self::default(), Self::step)
    }

    fn step(self, c: char) -> Self {
        let width = match c {
            c if is_unseen(c) => return self,
            '\t' => 4 - self.column % 4,
            '\u{2001}' | '\u{2003}' | '\u{3000}' => 2,
            _ => 1,
        };
        Self { column: self.column + width, blanks: self.blanks + 1 }
    }

    /// Deeper than `other` by looks and by count. Behind a dash, tabs and wide
    /// blanks seldom line up: the second key of an item then stands a little to
    /// the right of the first, behind no more blanks, and is no part of its value.
    fn beyond(self, other: Self) -> bool {
        self.column > other.column && self.blanks > other.blanks
    }
}

/// `raw` without the first `columns` of its indentation.
fn dedent(raw: &str, columns: usize) -> &str {
    let mut at = Indent::default();
    for (i, c) in raw.char_indices() {
        let next = at.step(c);
        // (What nobody sees goes with the blanks before it.)
        if !is_blank(c) || at.column >= columns && next.column > at.column {
            return &raw[i..];
        }
        at = next;
    }
    ""
}

// ------------------------------------------------------------------ reading

struct Line<'a> {
    raw: &'a str,
    /// Where its text begins (bytes), and how far in that is.
    start: usize,
    indent: Indent,
}

impl<'a> Line<'a> {
    fn new(raw: &'a str) -> Self {
        let start = raw.len() - raw.trim_start_matches(is_blank).len();
        Self { raw, start, indent: Indent::behind(&raw[..start]) }
    }

    fn text(&self) -> &'a str {
        self.raw[self.start..].trim_end_matches(is_blank)
    }

    /// Blank, or only a comment.
    fn is_idle(&self) -> bool {
        let t = self.text();
        t.is_empty() || t.starts_with('#')
    }

    /// `key: …` with only wide or no-break blanks in front of it. Behind the value
    /// of a key at the very left that is the next field: nobody indents one, but a
    /// Chinese keyboard or a web page easily leaves such a blank.
    fn has_slipped(&self) -> bool {
        !self.raw[..self.start].contains([' ', '\t']) && key_of(self.text(), false).is_some()
    }
}

struct Parser<'a> {
    lines: Vec<Line<'a>>,
    at: usize,
}

fn is_item(text: &str) -> bool {
    text.strip_prefix('-').is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace))
}

/// `# …` (but not `#123` or `#ff0000`, which people write as values).
fn is_comment(text: &str) -> bool {
    text.strip_prefix('#').is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace))
}

/// `text` up to a comment, and whether there was one.
fn uncomment(text: &str) -> (&str, bool) {
    let hit = text.char_indices().zip(text.chars().skip(1)).find(|((i, c), next)| c.is_whitespace() && *next == '#' && is_comment(&text[i + c.len_utf8()..]));
    match hit {
        Some(((i, _), _)) => (text[..i].trim_end(), true),
        None => (text, false),
    }
}

/// `key: rest`. `loose` also takes `key:rest`, which is not YAML but is written.
fn key_of(text: &str, loose: bool) -> Option<(String, &str)> {
    if let Some(q) = text.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let chars: Vec<char> = text[1..].chars().collect();
        let (mut at, mut key) = (0, String::new());
        if !unquote(&chars, &mut at, q, &mut key) {
            return None;
        }
        let end = 1 + chars[..at].iter().map(|c| c.len_utf8()).sum::<usize>();
        return Some((key, text[end..].trim_start().strip_prefix(':')?.trim_start_matches(is_blank)));
    }
    if loose {
        let (k, r) = text.split_once(':')?;
        if k.len() > 1 && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) && !r.starts_with("//") {
            return Some((k.to_string(), r.trim_start_matches(is_blank)));
        }
    }
    let colon = text.match_indices(':').map(|(i, _)| i).find(|i| text[i + 1..].is_empty() || text[i + 1..].starts_with(char::is_whitespace))?;
    let key = text[..colon].trim_end();
    // A long run of words before a colon is prose.
    let ok = key.chars().next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '<' | '*')) && key.len() <= 80 && key.split_whitespace().count() <= 3 && !key.contains(['"', '{', '[', '#', '`']);
    ok.then(|| (key.to_string(), text[colon + 1..].trim_start_matches(is_blank)))
}

/// A plain word as the value it stands for. Numbers with a point stay text
/// ("1.10" is a version, not 1.1).
fn scalar(t: &str) -> Value {
    match t {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "true" | "True" | "TRUE" => return Value::Bool(true),
        "false" | "False" | "FALSE" => return Value::Bool(false),
        _ => {}
    }
    let digits = t.strip_prefix('-').unwrap_or(t);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && (digits == "0" || !digits.starts_with('0')) {
        if let Ok(n) = t.parse::<i64>() {
            return Value::from(n);
        }
    }
    Value::String(t.to_string())
}

/// The character `\c` stands for inside double quotes, with the characters
/// behind it for `\xNN` and `\uNNNN`. `None`: the backslash is meant
/// (`"C:\Users"`).
fn escape(c: char, behind: &mut dyn FnMut(usize) -> Option<u32>) -> Option<char> {
    Some(match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        'e' => '\u{1b}',
        '"' | '\\' | '/' | ' ' => c,
        'x' => return char::from_u32(behind(2)?),
        'u' => return char::from_u32(behind(4)?),
        'U' => return char::from_u32(behind(8)?),
        _ => return None,
    })
}

/// Reads quoted text from `chars[*at..]` (behind the opening quote) into
/// `out`. Returns true at the closing quote, false at the end of `chars`.
fn unquote(chars: &[char], at: &mut usize, q: char, out: &mut String) -> bool {
    while let Some(&c) = chars.get(*at) {
        *at += 1;
        if c == q {
            if q == '\'' && chars.get(*at) == Some(&'\'') {
                *at += 1;
                out.push('\'');
                continue;
            }
            return true;
        }
        if c == '\\' && q == '"' {
            if let Some(&n) = chars.get(*at) {
                let mut used = 1;
                let got = escape(n, &mut |len| {
                    let hex: String = chars.get(*at + 1..*at + 1 + len)?.iter().collect();
                    used += len;
                    u32::from_str_radix(&hex, 16).ok()
                });
                match got {
                    Some(e) => {
                        out.push(e);
                        *at += used;
                    }
                    None => out.push('\\'),
                }
                continue;
            }
        }
        out.push(c);
    }
    false
}

impl<'a> Parser<'a> {
    /// The next line that says something: its indentation and text.
    fn next(&mut self) -> Option<(Indent, &'a str)> {
        while self.lines.get(self.at).is_some_and(Line::is_idle) {
            self.at += 1;
        }
        self.lines.get(self.at).map(|l| (l.indent, l.text()))
    }

    /// The fields of the block. A blank in front of the first one is a slip, and
    /// those below it count all the same; where it begins with indented prose,
    /// nothing further left is taken for a field.
    fn top(&mut self) -> Map<String, Value> {
        let Some((i, text)) = self.next() else { return Map::new() };
        let from = if key_of(text, true).is_some() { 0 } else { i.column };
        self.map(from, i, 0)
    }

    /// The keys of a map whose first line stands at `indent`. Those below it may
    /// stand a little further left (blanks of two kinds do not line up), as long
    /// as they are right of what the map itself belongs to: from column `from` on.
    fn map(&mut self, from: usize, indent: Indent, depth: usize) -> Map<String, Value> {
        let mut out = Map::new();
        while let Some((mut i, text)) = self.next() {
            if i.column < from {
                break;
            }
            let slipped = depth == 0 && i.beyond(indent) && self.lines[self.at].has_slipped();
            self.at += 1;
            if let Some((key, rest)) = key_of(text, depth == 0).filter(|_| slipped || !i.beyond(indent)) {
                // Only this line has slipped: what is below it goes by where the others stand.
                if slipped && self.lines.get(self.at).is_some_and(|l| l.raw.starts_with([' ', '\t', '-'])) {
                    i = indent;
                }
                let v = self.value(rest, i, depth);
                out.insert(key, v);
            }
        }
        out
    }

    /// The items of a list; `from` and `indent` as in [`Parser::map`].
    fn list(&mut self, from: usize, indent: Indent, depth: usize) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some((i, text)) = self.next() {
            if i.beyond(indent) && !(indent.blanks == 0 && self.lines[self.at].has_slipped()) {
                self.at += 1;
                continue;
            }
            if i.column < from || !is_item(text) {
                break;
            }
            let rest = text[1..].trim_start_matches(is_blank);
            if depth < MAX_DEPTH && (is_item(rest) || key_of(rest, false).is_some()) {
                // "- name: x" opens a map whose first line starts behind the dash.
                let line = &mut self.lines[self.at];
                line.start += text.len() - rest.len();
                line.indent = Indent::behind(&line.raw[..line.start]);
                let inner = line.indent;
                out.push(if is_item(rest) { Value::Array(self.list(i.column + 1, inner, depth + 1)) } else { Value::Object(self.map(i.column + 1, inner, depth + 1)) });
            } else {
                self.at += 1;
                let bare = rest.is_empty() || is_comment(rest);
                out.push(match bare.then(|| self.next()) {
                    None => self.value(rest, i, depth),
                    // The value of a bare dash stands right of it; the dash below it is
                    // the next item, also behind a list that is its value.
                    Some(Some((j, t))) if j.column > i.column => {
                        if is_item(t) && depth < MAX_DEPTH { Value::Array(self.list(i.column + 1, j, depth + 1)) } else { self.below(i, depth) }
                    }
                    Some(_) => Value::Null,
                });
            }
        }
        out
    }

    /// The value that starts with `rest` behind its key or dash.
    fn value(&mut self, rest: &'a str, indent: Indent, depth: usize) -> Value {
        if rest.is_empty() || is_comment(rest) {
            return self.below(indent, depth);
        }
        match rest.chars().next() {
            Some('|' | '>') if block_header(rest).is_some() => self.block(rest, indent),
            Some('"' | '\'') => self.quoted(rest, indent),
            Some('[' | '{') => match self.flow(rest, depth) {
                Some(v) => v,
                None => self.plain(rest, indent),
            },
            _ => self.plain(rest, indent),
        }
    }

    /// A value written on the lines below its key.
    fn below(&mut self, indent: Indent, depth: usize) -> Value {
        let Some((i, text)) = self.next() else { return Value::Null };
        if depth >= MAX_DEPTH {
            return Value::Null;
        }
        if is_item(text) && i.column >= indent.column {
            return Value::Array(self.list(indent.column, i, depth + 1));
        }
        if i.column <= indent.column {
            return Value::Null;
        }
        if key_of(text, false).is_some() {
            return Value::Object(self.map(indent.column + 1, i, depth + 1));
        }
        self.at += 1;
        self.value(text, indent, depth)
    }

    fn plain(&mut self, rest: &'a str, indent: Indent) -> Value {
        let (first, mut ended) = uncomment(rest);
        // Whether it began on the line of a key or a dash at the very left.
        let left = self.at.checked_sub(1).is_some_and(|i| self.lines[i].indent.blanks == 0);
        let mut out = first.to_string();
        let mut rows = 1;
        let mut blank = 0;
        while let Some(l) = self.lines.get(self.at).filter(|_| !ended) {
            let t = l.text();
            if t.is_empty() {
                blank += 1;
                self.at += 1;
                continue;
            }
            if l.indent.column <= indent.column || is_comment(t) || !l.indent.beyond(indent) && key_of(t, false).is_some() || left && l.has_slipped() {
                break;
            }
            let (t, cut) = uncomment(t);
            ended = cut;
            out.push_str(&if blank > 0 { "\n".repeat(blank) } else { " ".into() });
            out.push_str(t);
            self.at += 1;
            rows += 1;
            blank = 0;
        }
        if rows == 1 {
            scalar(&out)
        } else {
            Value::String(out)
        }
    }

    fn quoted(&mut self, rest: &'a str, indent: Indent) -> Value {
        let start = self.at;
        let q = if rest.starts_with('"') { '"' } else { '\'' };
        let mut out = String::new();
        let mut row: Vec<char> = rest[1..].chars().collect();
        loop {
            let mut at = 0;
            if unquote(&row, &mut at, q, &mut out) {
                let tail: String = row[at..].iter().collect();
                let tail = tail.trim();
                if tail.is_empty() || tail.starts_with('#') {
                    return Value::String(out);
                }
                break;
            }
            // On to the next line: a line break is a space, a blank line a break.
            let mut blank = 0;
            while self.lines.get(self.at).is_some_and(|l| l.text().is_empty()) {
                self.at += 1;
                blank += 1;
            }
            let Some(l) = self.lines.get(self.at).filter(|_| self.at - start < MAX_ROWS) else { break };
            self.at += 1;
            row = l.text().chars().collect();
            let glued = q == '"' && out.ends_with('\\');
            if glued {
                out.pop();
            }
            out.truncate(out.trim_end().len());
            if blank > 0 {
                out.push_str(&"\n".repeat(blank));
            } else if !glued {
                out.push(' ');
            }
        }
        // Quotes inside the quotes, or one that never ends.
        self.at = start;
        let t = rest.trim_end();
        if t.len() > 1 && t.ends_with(q) {
            let inner = &t[1..t.len() - 1];
            let closes_early = inner.find(q).is_some_and(|i| !inner[..i].ends_with([' ', '(']) && inner[i + 1..].starts_with([' ', ',', '.', ';', ')']));
            if !closes_early {
                return Value::String(inner.to_string());
            }
        }
        self.plain(rest, indent)
    }

    /// `|` keeps the line breaks, `>` joins lines into paragraphs.
    fn block(&mut self, header: &str, indent: Indent) -> Value {
        let (folded, chomp, width) = block_header(header).unwrap_or((false, ' ', None));
        let mut base = width.map(|w| indent.column + w);
        let mut rows: Vec<&str> = Vec::new();
        // The row before is indented by common blanks: a field that has slipped is
        // none of these rows then.
        let mut common = false;
        while let Some(l) = self.lines.get(self.at) {
            if l.text().is_empty() {
                rows.push("");
            } else {
                if l.indent.column <= indent.column || common && l.has_slipped() {
                    break;
                }
                common = l.raw.starts_with([' ', '\t']);
                rows.push(dedent(l.raw, *base.get_or_insert(l.indent.column)));
            }
            self.at += 1;
        }
        let end = rows.iter().rposition(|r| !r.is_empty()).map(|i| i + 1).unwrap_or(0);
        let trailing = rows.len() - end;
        let mut out = String::new();
        if folded {
            let mut blank = 0;
            let mut before_deep = false;
            for (i, r) in rows[..end].iter().enumerate() {
                if r.is_empty() {
                    blank += 1;
                    continue;
                }
                // Lines indented deeper than the rest keep their breaks.
                let deep = r.starts_with(is_blank);
                let breaks = if i == blank { blank } else if deep || before_deep { blank + 1 } else { blank };
                if breaks > 0 {
                    out.push_str(&"\n".repeat(breaks));
                } else if i > 0 {
                    out.push(' ');
                }
                out.push_str(r);
                blank = 0;
                before_deep = deep;
            }
        } else {
            out = rows[..end].join("\n");
        }
        match chomp {
            '-' => {}
            '+' => out.push_str(&"\n".repeat(trailing + usize::from(end > 0))),
            _ if end > 0 => out.push('\n'),
            _ => {}
        }
        Value::String(out)
    }

    /// `[…]` or `{…}`, also over several lines. `None` when it never closes or
    /// something follows it ("[pr] [text]").
    fn flow(&mut self, rest: &str, depth: usize) -> Option<Value> {
        let mut f = Flow { rows: &self.lines[self.at..], taken: 0, cur: rest.chars().chain(['\n']).collect(), i: 0 };
        let v = f.value(depth)?;
        let tail: String = f.cur[f.i.min(f.cur.len())..].iter().collect();
        let tail = tail.trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return None;
        }
        let taken = f.taken;
        self.at += taken;
        Some(v)
    }
}

/// Kind, chomping (`-`, `+` or a blank) and indentation of a block's first
/// line (`|`, `>-`, `|2+`); `None` when it is ordinary text (`> 5 files`).
fn block_header(t: &str) -> Option<(bool, char, Option<usize>)> {
    let (mark, _) = uncomment(t);
    let mut chomp = ' ';
    let mut width = None;
    for c in mark.chars().skip(1) {
        match c {
            '-' | '+' if chomp == ' ' => chomp = c,
            '1'..='9' if width.is_none() => width = Some(c as usize - '0' as usize),
            _ => return None,
        }
    }
    Some((mark.starts_with('>'), chomp, width))
}

/// Characters of a `[…]`, with the next lines loaded when they are needed.
struct Flow<'a, 'b> {
    rows: &'b [Line<'a>],
    taken: usize,
    cur: Vec<char>,
    i: usize,
}

impl Flow<'_, '_> {
    fn peek(&self) -> Option<char> {
        self.cur.get(self.i).copied()
    }

    fn step(&mut self) {
        self.i += 1;
        if self.i >= self.cur.len() && self.taken < self.rows.len().min(MAX_ROWS) {
            self.cur = self.rows[self.taken].raw.chars().chain(['\n']).collect();
            self.taken += 1;
            self.i = 0;
        }
    }

    fn space(&mut self) {
        while let Some(c) = self.peek() {
            if c == '#' && (self.i == 0 || is_blank(self.cur[self.i - 1])) {
                while self.peek().is_some_and(|c| c != '\n') {
                    self.step();
                }
            } else if !is_blank(c) {
                return;
            } else {
                self.step();
            }
        }
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.space();
        match self.peek()? {
            '[' => {
                self.step();
                let mut out = Vec::new();
                loop {
                    self.space();
                    match self.peek()? {
                        ']' => {
                            self.step();
                            return Some(Value::Array(out));
                        }
                        ',' => self.step(),
                        _ => {
                            let v = self.value(depth + 1)?;
                            self.space();
                            if self.peek() == Some(':') {
                                self.step();
                                let w = self.value(depth + 1)?;
                                out.push(Value::Object(Map::from_iter([(text(&v), w)])));
                            } else {
                                out.push(v);
                            }
                        }
                    }
                }
            }
            '{' => {
                self.step();
                let mut out = Map::new();
                loop {
                    self.space();
                    match self.peek()? {
                        '}' => {
                            self.step();
                            return Some(Value::Object(out));
                        }
                        ',' => self.step(),
                        c => {
                            let key = if matches!(c, '"' | '\'') { self.quoted(c)? } else { self.word(true)? };
                            self.space();
                            let mut v = Value::Null;
                            if self.peek() == Some(':') {
                                self.step();
                                self.space();
                                if !matches!(self.peek()?, ',' | '}') {
                                    v = self.value(depth + 1)?;
                                }
                            }
                            out.insert(key, v);
                        }
                    }
                }
            }
            q @ ('"' | '\'') => self.quoted(q).map(Value::String),
            _ => self.word(false).map(|w| scalar(&w)),
        }
    }

    fn quoted(&mut self, q: char) -> Option<String> {
        self.step();
        let mut out = String::new();
        loop {
            let row = self.taken;
            if unquote(&self.cur, &mut self.i, q, &mut out) {
                return Some(out);
            }
            // The end of the line; `step` loads the next one.
            self.i = self.cur.len().saturating_sub(1);
            self.step();
            if self.taken == row {
                return None;
            }
            out.truncate(out.trim_end().len());
            out.push(' ');
            while self.peek().is_some_and(|c| c != '\n' && is_blank(c)) {
                self.i += 1;
            }
        }
    }

    /// A word without quotes, up to a comma, a bracket or `: `. Brackets inside
    /// it belong to it: `Bash(git add, git rm)`, `src/*.{ts,tsx}`.
    fn word(&mut self, key: bool) -> Option<String> {
        let mut out = String::new();
        let mut open: Vec<char> = Vec::new();
        while let Some(c) = self.peek() {
            let next = self.cur.get(self.i + 1).copied().unwrap_or('\n');
            match c {
                '\n' => break,
                '(' => open.push(')'),
                '{' | '[' if !out.is_empty() && !out.ends_with(' ') => open.push(if c == '{' { '}' } else { ']' }),
                _ if open.last() == Some(&c) => {
                    open.pop();
                }
                ',' | ']' | '}' if open.is_empty() => break,
                ':' if open.is_empty() && (next.is_whitespace() || matches!(next, ',' | ']' | '}') || (key && out.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))) => break,
                '#' if out.ends_with(' ') => break,
                _ => {}
            }
            out.push(c);
            self.step();
        }
        let t = out.trim_matches(is_blank);
        (!t.is_empty()).then(|| t.to_string())
    }
}

// ------------------------------------------------------------------- values

/// A field by its name; capitals, `-` and `_` do not matter (`max-turns` is
/// also `maxTurns`).
pub fn field<'a>(fields: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    let plain = |s: &str| s.chars().filter(|c| !matches!(c, '-' | '_' | ' ')).flat_map(char::to_lowercase).collect::<String>();
    fields.get(name).or_else(|| {
        let want = plain(name);
        fields.iter().find(|(k, _)| plain(k) == want).map(|(_, v)| v)
    })
}

/// A value as text. Lists come back the way they were written (`[a, b]`),
/// maps as `key: value` (a sentence with a colon in it was taken for one).
pub fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Array(a) => format!("[{}]", a.iter().map(text).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => m.iter().map(|(k, v)| format!("{k}: {}", text(v)).trim_end().to_string()).collect::<Vec<_>>().join("; "),
        other => other.to_string(),
    }
}

/// A value as a list: a list, or text split at its commas (those inside
/// brackets and quotes do not count).
pub fn list(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = match v {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().map(text).collect(),
        Value::Object(m) => m.keys().cloned().collect(),
        _ => {
            let mut parts = vec![String::new()];
            let mut depth = 0usize;
            for c in text(v).chars() {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth = depth.saturating_sub(1),
                    ',' | '\n' if depth == 0 => {
                        parts.push(String::new());
                        continue;
                    }
                    _ => {}
                }
                parts.last_mut().expect("never empty").push(c);
            }
            parts
        }
    };
    for s in &mut out {
        *s = s.trim().trim_matches(['"', '\'']).to_string();
    }
    out.retain(|s| !s.is_empty());
    out
}

/// A value as yes or no; `None` when it is neither.
pub fn flag(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        _ => match text(v).to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" => Some(false),
            _ => None,
        },
    }
}

// -------------------------------------------------------------------- files

/// A Markdown file and its front matter.
#[derive(Debug)]
pub struct Doc {
    /// The whole file, with `\n` line breaks.
    pub raw: String,
    pub fields: Map<String, Value>,
    body: usize,
}

impl Doc {
    pub fn new(raw: &str) -> Self {
        let raw = raw.replace("\r\n", "\n");
        let (fields, rest) = split(&raw);
        let body = raw.len() - rest.len();
        Self { fields, body, raw }
    }

    /// The text without the front matter.
    pub fn body(&self) -> &str {
        self.raw[self.body..].trim()
    }
}

type Kept = HashMap<PathBuf, (u64, Option<SystemTime>, Arc<Doc>)>;
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// Reads a Markdown file. It is parsed again only when its size or time
/// changed: prompts ask for the same files every turn.
pub fn read(path: &Path) -> Option<Arc<Doc>> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= MAX_FILE)?;
    let (size, time) = (meta.len(), meta.modified().ok());
    let known = KEPT.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|k| k.get(path).cloned());
    if let Some((s, t, doc)) = &known {
        if *s == size && *t == time {
            return Some(doc.clone());
        }
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        // An editor is just saving it: the version from before will do.
        Err(_) => return known.map(|(_, _, doc)| doc),
    };
    let (raw, _) = crate::tools::text_file::decode(&bytes).ok()?;
    // (Nothing is written back from here: a broken byte is shown as such.)
    let doc = Arc::new(Doc::new(&crate::tools::text_file::readable(raw)));
    let mut kept = KEPT.lock().unwrap_or_else(|p| p.into_inner());
    let kept = kept.get_or_insert_with(HashMap::new);
    if kept.len() > 2_000 {
        kept.clear();
    }
    kept.insert(path.to_path_buf(), (size, time, doc.clone()));
    Some(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fields(yaml: &str) -> Value {
        let text = format!("---\n{yaml}\n---\nBody\n");
        let (m, body) = split(&text);
        assert_eq!(body, "Body\n", "{yaml}");
        Value::Object(m)
    }

    #[test]
    fn scalars_as_people_write_them() {
        assert_eq!(
            fields("name: code-review\ndescription: \"Reviews: the diff\" # why\nquoted: 'it''s'\nflag: true\noff: False\nturns: 30\nversion: 1.10\nzero: 007\nnothing:\ntilde: ~\nurl: https://x.y/z#frag"),
            json!({ "name": "code-review", "description": "Reviews: the diff", "quoted": "it's", "flag": true, "off": false, "turns": 30, "version": "1.10", "zero": "007", "nothing": null, "tilde": null, "url": "https://x.y/z#frag" })
        );
        // Not YAML, but everywhere.
        assert_eq!(
            fields("description: Use when: the user asks, e.g. \"fix it\"\nglobs: *.ts, **/*.tsx\nargument-hint: [pr-number] [text]\ncolor: #ff0000\nissue: see #12 first\nname:tight\nvi: Tiếng Việt: có dấu"),
            json!({ "description": "Use when: the user asks, e.g. \"fix it\"", "globs": "*.ts, **/*.tsx", "argument-hint": "[pr-number] [text]", "color": "#ff0000", "issue": "see #12 first", "name": "tight", "vi": "Tiếng Việt: có dấu" })
        );
        assert_eq!(
            fields("a: \"He said \"hi\" there\"\nb: 'It's fine'\nc: \"never closed\nd: \"one\" and \"two\"\ne: \"C:\\Users\\new\\x\"\nf: \"tab\\tu00e0: \\u00e0\""),
            json!({ "a": "He said \"hi\" there", "b": "It's fine", "c": "\"never closed", "d": "\"one\" and \"two\"", "e": "C:\\Users\new\\x", "f": "tab\tu00e0: à" })
        );
    }

    #[test]
    fn text_over_several_lines() {
        assert_eq!(fields("description: >\n  First line\n  second line.\n\n  New paragraph.\nname: x"), json!({ "description": "First line second line.\nNew paragraph.\n", "name": "x" }));
        assert_eq!(fields("a: >-\n  one\n  two\nb: |\n  one\n    two\n\n  three\n\nc: |+\n  keep\n\nd: |-\n  # not a comment\n  --- nor an end"), json!({ "a": "one two", "b": "one\n  two\n\nthree\n", "c": "keep\n\n", "d": "# not a comment\n--- nor an end" }));
        assert_eq!(fields("a: >-\n  text\n    code 1\n    code 2\n  text"), json!({ "a": "text\n  code 1\n  code 2\ntext" }));
        assert_eq!(fields("description: plain text that\n  goes on here\n  and here.\nname: x"), json!({ "description": "plain text that goes on here and here.", "name": "x" }));
        assert_eq!(fields("description: \"quoted text that\n  goes on\n\n  after a gap\"\nname: x"), json!({ "description": "quoted text that goes on\nafter a gap", "name": "x" }));
        assert_eq!(fields("description:\n  On the next line\n  and the one after\nquoted:\n  \"There: too\"\nsay: > 5 files"), json!({ "description": "On the next line and the one after", "quoted": "There: too", "say": "> 5 files" }));
    }

    #[test]
    fn lists_and_maps() {
        assert_eq!(
            fields("tools: [Read, \"Grep\", 'Glob',]\nsame:\n- a\n- b # why\nin:\n  - \"x: y\"\n  - name: n\n    value: 2\n  - - deep\ncsv: Read, Grep, Bash(git add:*)\ncall: [Bash(git add, git rm), src/*.{ts,tsx}]\nempty: []"),
            json!({ "tools": ["Read", "Grep", "Glob"], "same": ["a", "b"], "in": ["x: y", { "name": "n", "value": 2 }, ["deep"]], "csv": "Read, Grep, Bash(git add:*)", "call": ["Bash(git add, git rm)", "src/*.{ts,tsx}"], "empty": [] })
        );
        assert_eq!(
            fields("metadata:\n  hermes:\n    tags: [a, b]\n  author: me\npermission:\n  bash:\n    \"*\": deny\n    \"gh api \\\"x\\\" *\": allow\n  edit: deny\ntools:\n  write: false"),
            json!({ "metadata": { "hermes": { "tags": ["a", "b"] }, "author": "me" }, "permission": { "bash": { "*": "deny", "gh api \"x\" *": "allow" }, "edit": "deny" }, "tools": { "write": false } })
        );
        // JSON in one line, and spread out the way OpenClaw's skills have it.
        assert_eq!(fields(r#"metadata: {"nanobot":{"emoji":"🧵","os":["darwin","linux"],"n":1}}"#), json!({ "metadata": { "nanobot": { "emoji": "🧵", "os": ["darwin", "linux"], "n": 1 } } }));
        assert_eq!(
            fields("metadata:\n  {\n    \"openclaw\":\n      {\n        \"os\": [\"win32\"], # only there\n        \"requires\": { \"bins\": [\"gh\"], },\n      },\n  }\nname: x"),
            json!({ "metadata": { "openclaw": { "os": ["win32"], "requires": { "bins": ["gh"] } } }, "name": "x" })
        );
        assert_eq!(fields("tools: [\n  Read,\n  Grep\n]\nname: x\nm: {a: 1, b:2, c}"), json!({ "tools": ["Read", "Grep"], "name": "x", "m": { "a": 1, "b": 2, "c": null } }));
    }

    #[test]
    fn what_is_no_front_matter_stays_text() {
        for t in ["", "# Title\n\ntext", "---\nname: x\nno end", "---", "text\n---\nname: x\n---\n", "---\nJust some words.\n---\nmore"] {
            let (m, body) = split(t);
            assert!(m.is_empty() && body == t, "{t:?}");
        }
        assert_eq!(split("---\n---\nBody"), (Map::new(), "Body"));
        // Byte order mark, CRLF, spaces behind the marks, `...` as the end.
        let (m, body) = split("\u{feff}---  \r\nname: x\r\ndescription: |\r\n  a\r\n  b\r\n... \r\nBody\r\n");
        assert_eq!((Value::Object(m), body), (json!({ "name": "x", "description": "a\nb\n" }), "Body\r\n"));
    }

    #[test]
    fn nonsense_is_skipped() {
        assert_eq!(fields("name: x\n%%% what\n   stray: deeper\n- item\nlist: [a, b\nnext: y\nbrace: {a: [1}\n}\nlast: z"), json!({ "name": "x", "list": "[a, b", "next": "y", "brace": "{a: [1}", "last": "z" }));
        // Deep nesting neither overflows the stack nor takes for ever.
        let deep = format!("a: {}\nb: 1", "[".repeat(50_000));
        assert_eq!(fields(&deep)["b"], 1);
        let stairs: String = (0..300).map(|i| format!("{}k:\n", " ".repeat(i))).collect();
        assert!(fields(&stairs)["k"].is_object());
        let open = "a: [\nb: \"\n".repeat(4_000);
        let t = std::time::Instant::now();
        fields(&open);
        assert!(t.elapsed().as_secs() < 5);
        // Every prefix of a file with letters of several bytes.
        let whole = "---\nname: \"Tiếng\\u00e0 Việt\"\ndescription: >-\n  Đọc [tệp\ntags: ['ă', {ê: ô}]\n---\nXong";
        for i in (0..whole.len()).filter(|i| whole.is_char_boundary(*i)) {
            split(&whole[..i]);
        }
    }

    /// As skills and rules come from a Chinese keyboard or a web page. These
    /// files once ended the program at every message.
    #[test]
    fn wide_blanks_in_front_of_a_list() {
        assert_eq!(fields("name: bao-cao\ndescription: Lập báo cáo tuần\nmetadata:\n\u{3000}- name: a"), json!({ "name": "bao-cao", "description": "Lập báo cáo tuần", "metadata": [{ "name": "a" }] }));
        assert_eq!(fields("name: zhoubao\ndescription: 帮你写周报\nmetadata:\n\u{3000}\u{3000}- author: 小唐"), json!({ "name": "zhoubao", "description": "帮你写周报", "metadata": [{ "author": "小唐" }] }));
        assert_eq!(fields("applyTo: \"**/*.py\"\ntags:\n\u{3000}- name: a"), json!({ "applyTo": "**/*.py", "tags": [{ "name": "a" }] }));
        assert_eq!(fields("name: helper\ndescription: d\ntools:\n\u{2003}- name: a"), json!({ "name": "helper", "description": "d", "tools": [{ "name": "a" }] }));
        assert_eq!(fields("in:\n\u{3000}- - deep\n\u{3000}- a\n\u{3000}\u{3000}b"), json!({ "in": [["deep"], "a b"] }));
    }

    #[test]
    fn blanks_of_every_kind_indent() {
        let plain = "metadata:\n  hermes:\n    tags: [a,b]\n  author: me\nsteps:\n- id: one\n  run: x\n-  id: two\n   run: y\nin:\n    - - deep\n    - z\nbare:\n-\n  - deep\n  - er\n- z";
        let want = json!({ "metadata": { "hermes": { "tags": ["a", "b"] }, "author": "me" }, "steps": [{ "id": "one", "run": "x" }, { "id": "two", "run": "y" }], "in": [["deep"], "z"], "bare": [["deep", "er"], "z"] });
        assert_eq!(fields(plain), want);
        for blank in ["\u{3000}", "\u{a0}", "\u{2003}", "\t"] {
            assert_eq!(fields(&plain.replace(' ', blank)), want, "{blank:?}");
            let front: Vec<String> = plain.lines().map(|l| format!("{}{}", blank.repeat(l.len() - l.trim_start().len()), l.trim_start())).collect();
            assert_eq!(fields(&front.join("\n")), want, "{blank:?} only in front");
        }
        // Two kinds in one header: what stands below what is seen.
        assert_eq!(fields("metadata:\n\u{3000}author: me\n  hermes:\n\u{3000}\u{3000}os: win\n    n: 1\n\u{3000}v: 2"), json!({ "metadata": { "author": "me", "hermes": { "os": "win", "n": 1 }, "v": 2 } }));
        assert_eq!(fields("metadata:\n  hermes:\n\ttags: [a]\n\u{a0} author: me"), json!({ "metadata": { "hermes": { "tags": ["a"] }, "author": "me" } }));
        // What nobody sees takes no room and gets into no value.
        assert_eq!(fields("\u{feff}name: x\nmetadata:\n\u{feff}  author: me\n  \u{200b}v: 2\ntags: [\n\u{feff}a,\n b]"), json!({ "name": "x", "metadata": { "author": "me", "v": 2 }, "tags": ["a", "b"] }));
        let (m, body) = split("\u{feff}\u{feff}---\nname: x\n\u{feff}---\nBody");
        assert_eq!((Value::Object(m), body), (json!({ "name": "x" }), "Body"));
        // Text over several lines, and blanks inside a text, which are its own.
        assert_eq!(
            fields("a: |\n\u{3000}one\n\u{3000}\u{3000}two\n\n  three\nb: >\n\u{a0}\u{a0}long\n\u{a0}\u{a0}text\nc: goes\n\u{3000}on\nd: \"so\n\u{3000}does this\""),
            json!({ "a": "one\n\u{3000}two\n\nthree\n", "b": "long text\n", "c": "goes on", "d": "so does this" })
        );
        assert_eq!(fields("description:\u{3000}日报\u{3000}周报\ntags:\n-\u{3000}周报\nmap:\n  k:\u{3000}v"), json!({ "description": "日报\u{3000}周报", "tags": ["周报"], "map": { "k": "v" } }));
    }

    #[test]
    fn a_blank_before_the_first_field_loses_none() {
        for blank in [" ", "\u{a0}", "\u{3000}"] {
            assert_eq!(fields(&format!("{blank}name: x\ndescription: y\nmetadata:\n  v: 1")), json!({ "name": "x", "description": "y", "metadata": { "v": 1 } }), "{blank:?}");
        }
        // Prose between two rules, its first line indented.
        let text = "---\n   A title\n\nAuthor: me\n---\nmore";
        assert_eq!(split(text), (Map::new(), text));
    }

    #[test]
    fn a_wide_blank_before_a_later_field_loses_none() {
        for blank in ["\u{3000}", "\u{a0}"] {
            assert_eq!(fields(&format!("name: bao-cao\n{blank}description: Lập báo cáo tuần")), json!({ "name": "bao-cao", "description": "Lập báo cáo tuần" }), "{blank:?}");
            assert_eq!(fields(&format!("globs: *.ts\n{blank}alwaysApply: true")), json!({ "globs": "*.ts", "alwaysApply": true }), "{blank:?}");
            // Behind quotes, lists and blocks, with something below it itself.
            assert_eq!(
                fields(&format!("name: \"x\"\n{blank}metadata:\n  v: 1\ntools:\n- Read\n{blank}tags:\n- a\n{blank}description: >-\n  Lập báo\n  cáo\n{blank}model: y")),
                json!({ "name": "x", "metadata": { "v": 1 }, "tools": ["Read"], "tags": ["a"], "description": "Lập báo cáo", "model": "y" }),
                "{blank:?}"
            );
            // All of them but the first stand further in.
            assert_eq!(fields(&format!("name: x\n{blank}description: d\n{blank}metadata:\n{blank}{blank}v: 1\n{blank}model: y")), json!({ "name": "x", "description": "d", "metadata": { "v": 1 }, "model": "y" }), "{blank:?}");
        }
        // Below a key without a value it is a part of that, and so it is in a text
        // whose own lines have such blanks. With a common blank a text goes on.
        assert_eq!(fields("description:\n\u{3000}Lập báo cáo.\n\u{3000}Lưu ý: chỉ dùng nội bộ\nname: x\n y: z"), json!({ "description": "Lập báo cáo. Lưu ý: chỉ dùng nội bộ", "name": "x y: z" }));
        assert_eq!(fields("a: |\n\u{3000}\u{3000}帮你写周报\n\u{3000}\u{3000}注意: 只写周报\nb: x"), json!({ "a": "帮你写周报\n注意: 只写周报\n", "b": "x" }));
    }

    /// Headers put together from blanks of every kind, beginnings without an end
    /// and letters of several bytes, the same ones every time.
    #[test]
    fn no_header_makes_it_fail() {
        const BLANKS: &[&str] = &[" ", "  ", "\t", "\u{3000}", "\u{a0}", "\u{2003}", "\u{feff}", "\u{200b}", "\u{85}", "\r"];
        const PIECES: &[&str] = &[
            "metadata:", "- ", "- name: a", "-\u{3000}", "- - ", "-", "k: v", "ten:\u{3000}x", "d: |", ">-", "|2", ":", "\"", "'", "[a, ", "]", "{b: ", "}", " # c", "#", "\\u12", "\\x4", "ế", "周报", "😀", "\u{301}", "---", "...",
        ];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut pick = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..20_000 {
            let mut head = String::from("---\nmetadata:\n");
            for _ in 0..1 + pick(8) {
                for _ in 0..pick(4) {
                    head.push_str(BLANKS[pick(BLANKS.len())]);
                }
                for _ in 0..pick(4) {
                    head.push_str(PIECES[pick(PIECES.len())]);
                }
                head.push('\n');
            }
            head.push_str("---\nBody");
            let read = std::panic::catch_unwind(|| {
                let (fields, body) = split(&head);
                assert!(body == "Body" || head.ends_with(body));
                fields.values().for_each(|v| drop((text(v), list(v), flag(v))));
            });
            assert!(read.is_ok(), "{head:?}");
        }
    }

    #[test]
    fn values_for_their_readers() {
        let f = fields("max-turns: 12\ntools: Read, Bash(git log, git diff), \"Grep\"\npaths:\n  - src/**\nhint: [file]\non: yes\ndescription:\n  Use when: asked");
        let m = f.as_object().unwrap();
        assert_eq!(field(m, "maxTurns"), Some(&json!(12)));
        assert_eq!(list(&m["tools"]), ["Read", "Bash(git log, git diff)", "Grep"]);
        assert_eq!(list(&m["paths"]), ["src/**"]);
        assert_eq!((text(&m["hint"]), text(&m["description"])), ("[file]".into(), "Use when: asked".into()));
        assert_eq!((flag(&m["on"]), flag(&m["max-turns"]), flag(&json!(false))), (Some(true), None, Some(false)));
    }

    #[test]
    fn files_are_read_again_when_they_change() {
        let dir = std::env::temp_dir().join(format!("punibot-fm-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("SKILL.md");
        std::fs::write(&p, "---\r\nname: a\r\n---\r\n\r\n# One\r\ntext\r\n").unwrap();
        let first = read(&p).unwrap();
        assert_eq!((first.body(), &first.fields["name"]), ("# One\ntext", &json!("a")));
        assert!(Arc::ptr_eq(&first, &read(&p).unwrap()), "kept");
        // PowerShell's `>` writes UTF-16.
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("---\nname: bb\n---\nHai".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&p, bytes).unwrap();
        assert_eq!(read(&p).unwrap().fields["name"], "bb");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(read(&p).is_none());
    }
}
