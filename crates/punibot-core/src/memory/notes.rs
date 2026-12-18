//! MEMORY.md and USER.md read as a list of entries, and the changes the model
//! may make to it.
//!
//! The files are the user's as well, so any Markdown is read and kept. An entry
//! is a bullet (with its further lines; a nested bullet is an entry of its own
//! and goes when its parent goes) or a paragraph. Headings, rules, comments and
//! front matter stay where they are. What the template came with and nobody
//! filled in ("(Important facts about the user)") is no entry and is not shown
//! to the model.

use std::collections::HashSet;

use super::guard::{compose, visible};

/// Longest entry the model may write.
pub const MAX_ENTRY: usize = 1_000;
/// Where new entries go in a file that is divided by headings.
const NEW_SECTION: &str = "Notes";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Line {
    Blank,
    Heading(u8),
    /// A rule, a comment, front matter, a bullet without text.
    Aside,
    /// A line of this entry.
    Of(usize),
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    /// Without the bullet; the line breaks of the file.
    text: String,
    /// Its own lines are `first..own`; with everything nested below, `first..end`.
    first: usize,
    own: usize,
    end: usize,
    /// What stands before the text of a bullet (`  - `); empty for a paragraph.
    lead: String,
    /// What stands before its further lines.
    pad: String,
    parent: Option<usize>,
    /// Left from the template.
    blank: bool,
}

/// What an operation did.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Added(String),
    /// It was there already.
    Same(String),
    Replaced { before: String, after: String },
    /// The entry, then what was nested below it.
    Removed(Vec<String>),
}

#[derive(Clone)]
pub struct Notes {
    lines: Vec<String>,
    eol: &'static str,
    kinds: Vec<Line>,
    entries: Vec<Entry>,
    /// The template's lines and (folded) entries.
    given: HashSet<String>,
    blanks: HashSet<String>,
    /// The template's own title, first for a file that starts empty.
    title: String,
}

// ------------------------------------------------------------------- reading

fn width(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// Bytes of indentation, bullet and the space after it.
fn lead_of(line: &str) -> Option<usize> {
    let t = line.trim_start();
    let indent = line.len() - t.len();
    let mark = match t.chars().next()? {
        '-' | '*' | '+' => 1,
        '•' => '•'.len_utf8(),
        '0'..='9' => {
            let n = t.bytes().take_while(u8::is_ascii_digit).count();
            if n > 3 || !t[n..].starts_with(['.', ')']) {
                return None;
            }
            n + 1
        }
        _ => return None,
    };
    let rest = &t[mark..];
    let space = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    (space > 0 || rest.is_empty() || t.starts_with('•')).then_some(indent + mark + space)
}

fn heading(t: &str) -> Option<u8> {
    let n = t.bytes().take_while(|b| *b == b'#').count();
    ((1..=6).contains(&n) && (t.len() == n || t[n..].starts_with(' '))).then_some(n as u8)
}

fn rule(t: &str) -> bool {
    let mut marks = t.chars().filter(|c| !c.is_whitespace());
    let Some(first @ ('-' | '*' | '_' | '=')) = marks.next() else { return false };
    t.len() >= 3 && marks.all(|c| c == first)
}

/// Lines of `---` front matter at the top.
fn front_matter(lines: &[String]) -> usize {
    if lines.first().is_none_or(|l| l.trim_end() != "---") {
        return 0;
    }
    let Some(end) = lines[1..].iter().take(40).position(|l| l.trim_end() == "---") else { return 0 };
    let keys = |l: &String| l.trim().is_empty() || l.starts_with([' ', '\t', '-', '#']) || l.split_once(':').is_some_and(|(k, _)| !k.is_empty() && !k.contains(' '));
    if end > 0 && lines[1..=end].iter().all(keys) {
        end + 2
    } else {
        0
    }
}

fn scan(lines: &[String]) -> (Vec<Line>, Vec<Entry>) {
    let mut kinds = vec![Line::Blank; lines.len()];
    let mut entries: Vec<Entry> = Vec::new();
    // Bullets that can still take nested lines: their indentation and entry.
    let mut open: Vec<(usize, usize)> = Vec::new();
    // The entry that plain lines go on.
    let mut now: Option<usize> = None;
    let mut fence: Option<&str> = None;
    let mut comment = false;
    let start = front_matter(lines);
    kinds[..start].fill(Line::Aside);
    for i in start..lines.len() {
        let line = compose(&lines[i]);
        let t = line.trim();
        if let (Some(mark), Some(e)) = (fence, now) {
            if t.starts_with(mark) {
                fence = None;
            }
            kinds[i] = Line::Of(e);
            entries[e].own = i + 1;
            let inner = line.strip_prefix(entries[e].pad.as_str()).unwrap_or(line.trim_start()).trim_end().to_string();
            entries[e].text.push('\n');
            entries[e].text.push_str(&inner);
            continue;
        }
        if comment || t.starts_with("<!--") {
            comment = !t.contains("-->");
            kinds[i] = Line::Aside;
            now = None;
            continue;
        }
        if t.is_empty() {
            continue;
        }
        if let Some(level) = heading(t) {
            kinds[i] = Line::Heading(level);
            open.clear();
            now = None;
            continue;
        }
        if rule(t) {
            kinds[i] = Line::Aside;
            open.clear();
            now = None;
            continue;
        }
        let indent = width(&line);
        let gap = i == 0 || kinds[i - 1] == Line::Blank;
        let lead = lead_of(&line);
        if lead.is_none() {
            // Goes on with the entry above: right below it, or indented like its text.
            if let Some(e) = now.filter(|e| !gap || !entries[*e].lead.is_empty() && indent >= entries[*e].pad.len()) {
                kinds[i] = Line::Of(e);
                // With the empty lines between its paragraphs.
                let breaks = i + 1 - entries[e].own;
                entries[e].text.push_str(&"\n".repeat(breaks));
                entries[e].text.push_str(t);
                entries[e].own = i + 1;
                fence = fence_of(t);
                continue;
            }
        }
        while open.last().is_some_and(|(w, _)| *w >= indent) {
            open.pop();
        }
        let text = line[lead.unwrap_or(0)..].trim().to_string();
        if text.is_empty() {
            kinds[i] = Line::Aside;
            now = None;
            continue;
        }
        fence = fence_of(&text);
        let spaces = line[..line.len() - line.trim_start().len()].to_string();
        let parent = open.last().map(|(_, e)| *e);
        let pad = match lead {
            Some(n) => format!("{spaces}{}", " ".repeat(line[spaces.len()..n].chars().count())),
            None => spaces,
        };
        kinds[i] = Line::Of(entries.len());
        now = Some(entries.len());
        if lead.is_some() {
            open.push((indent, entries.len()));
        }
        entries.push(Entry { text, first: i, own: i + 1, end: i + 1, lead: line[..lead.unwrap_or(0)].to_string(), pad, parent, blank: false });
    }
    for k in (0..entries.len()).rev() {
        entries[k].end = entries[k].end.max(entries[k].own);
        if let Some(p) = entries[k].parent {
            entries[p].end = entries[p].end.max(entries[k].end);
        }
    }
    (kinds, entries)
}

/// A code fence this line opens.
fn fence_of(t: &str) -> Option<&'static str> {
    ["```", "~~~"].into_iter().find(|m| t.starts_with(m) && !t[3..].contains(m))
}

fn split(raw: &str) -> Vec<String> {
    let text = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines
}

// ----------------------------------------------------------------- comparing

/// Small letters, plain quotes and dashes, single spaces, no emphasis; and for
/// every byte of the result where its character starts in `text`.
fn folded(text: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len());
    let mut from: Vec<usize> = Vec::with_capacity(text.len() + 1);
    let mut space = None;
    for (i, c) in text.char_indices() {
        let c = match c {
            '*' | '`' => continue,
            c if c.is_whitespace() => {
                space = space.or(Some(i));
                continue;
            }
            '"' | '\u{2018}'..='\u{201F}' | '\u{2032}' | '\u{2033}' => '\'',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            c => c,
        };
        if let Some(s) = space.take().filter(|_| !out.is_empty()) {
            out.push(' ');
            from.push(s);
        }
        for low in c.to_lowercase() {
            out.push(low);
            from.extend(std::iter::repeat_n(i, low.len_utf8()));
        }
    }
    from.push(text.trim_end().len());
    (out, from)
}

pub fn fold(text: &str) -> String {
    folded(&compose(text)).0
}

fn words(text: &str) -> Vec<String> {
    fold(text).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// What an entry says, for telling doubles: a full stop makes no difference.
fn same_key(text: &str) -> String {
    fold(text).trim_end_matches(['.', ';', ',', '!']).to_string()
}

/// On one line, at most `n` characters.
pub fn clip(text: &str, n: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        flat
    } else {
        format!("{}…", flat.chars().take(n).collect::<String>().trim_end())
    }
}

/// The one place in `text` where `piece` stands (bytes).
fn place_in(text: &str, piece: &str) -> Result<(usize, usize), usize> {
    let exact: Vec<usize> = text.match_indices(piece).map(|(i, _)| i).collect();
    match exact.len() {
        1 => return Ok((exact[0], exact[0] + piece.len())),
        0 => {}
        n => return Err(n),
    }
    let (hay, from) = folded(text);
    let needle = fold(piece);
    if needle.is_empty() {
        return Err(0);
    }
    let hits: Vec<usize> = hay.match_indices(&needle).map(|(i, _)| i).collect();
    let [at] = hits.as_slice() else { return Err(hits.len()) };
    let last = from[at + needle.len() - 1];
    Ok((from[*at], last + text[last..].chars().next().map_or(0, char::len_utf8)))
}

/// One entry out of what the model wrote for it: no bullet, no heading marks, one line.
fn one_line(content: &str) -> String {
    let text = visible(content);
    let plain = |l: &str| {
        let l = l[lead_of(l).unwrap_or(0)..].trim();
        if heading(l).is_some() { l.trim_start_matches('#').trim().to_string() } else { l.to_string() }
    };
    text.lines().map(plain).collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Entries in the text of an `add`: several bullets are several entries; a
/// heading or a "Preferences:" above them only names them.
pub fn entries_of(content: &str) -> Vec<String> {
    let text = visible(content);
    if !text.lines().any(|l| lead_of(l).is_some()) {
        let one = one_line(&text);
        return if one.is_empty() { Vec::new() } else { vec![one] };
    }
    let mut out: Vec<String> = Vec::new();
    let mut in_bullet = false;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            in_bullet = false;
            continue;
        }
        match lead_of(line) {
            Some(n) => {
                out.push(line[n..].trim().to_string());
                in_bullet = true;
            }
            None if in_bullet && heading(t).is_none() => {
                if let Some(last) = out.last_mut() {
                    last.push(' ');
                    last.push_str(t);
                }
            }
            None if heading(t).is_some() || t.ends_with(':') => in_bullet = false,
            None => out.push(t.to_string()),
        }
    }
    out.iter().map(|e| one_line(e)).filter(|e| !e.is_empty()).collect()
}

// --------------------------------------------------------------------- notes

impl Notes {
    /// `template` is the text the file was created with.
    pub fn parse(raw: &str, template: &str) -> Self {
        let given = split(template);
        let (kinds, entries) = scan(&given);
        let title = given.iter().zip(&kinds).find(|(_, k)| **k == Line::Heading(1)).map(|(l, _)| l.trim().to_string()).unwrap_or_default();
        let mut notes = Self {
            lines: split(raw),
            eol: if raw.contains("\r\n") { "\r\n" } else { "\n" },
            kinds: Vec::new(),
            entries: Vec::new(),
            given: given.iter().map(|l| l.trim().to_string()).collect(),
            blanks: entries.iter().map(|e| fold(&e.text)).collect(),
            title,
        };
        notes.rescan();
        notes
    }

    /// The lines of `form` say nothing either: an older version made the file
    /// with it.
    pub fn and_form(mut self, form: &str) -> Self {
        let lines = split(form);
        self.blanks.extend(scan(&lines).1.iter().map(|e| fold(&e.text)));
        self.given.extend(lines.iter().map(|l| l.trim().to_string()));
        self.rescan();
        self
    }

    fn rescan(&mut self) {
        (self.kinds, self.entries) = scan(&self.lines);
        for e in &mut self.entries {
            e.blank = self.blanks.contains(&fold(&e.text));
        }
    }

    /// The file as it is to be written.
    pub fn text(&self) -> String {
        let mut out = self.lines.join(self.eol);
        out.truncate(out.trim_end().len());
        if !out.is_empty() {
            out.push_str(self.eol);
        }
        out
    }

    fn filled(&self) -> impl Iterator<Item = (usize, &Entry)> {
        self.entries.iter().enumerate().filter(|(_, e)| !e.blank)
    }

    /// What the entries say, in order.
    pub fn list(&self) -> Vec<String> {
        self.filled().map(|(_, e)| e.text.clone()).collect()
    }

    /// Nobody wrote anything into it yet.
    pub fn untouched(&self) -> bool {
        self.lines.iter().all(|l| l.trim().is_empty() || self.given.contains(l.trim()))
    }

    /// What the model sees of the file.
    pub fn shown(&self) -> String {
        self.render(false, |_| None)
    }

    /// Characters that count against the limit.
    pub fn size(&self) -> usize {
        self.shown().chars().count()
    }

    /// The file without template lines, comments and rules, and without
    /// headings that have nothing below them. `nested`: it goes below a
    /// heading of level 2. `instead` may put a note in the place of an entry.
    pub fn render(&self, nested: bool, instead: impl Fn(&str) -> Option<String>) -> String {
        let level = |k: &Line| if let Line::Heading(n) = k { Some(*n) } else { None };
        let own_title = |i: usize| !self.title.is_empty() && self.lines[i].trim() == self.title;
        let top = self.kinds.iter().enumerate().filter(|(i, _)| !own_title(*i)).filter_map(|(_, k)| level(k)).min().unwrap_or(3);
        let deeper = if nested { 3usize.saturating_sub(top as usize) } else { 0 };
        let mut out: Vec<String> = Vec::new();
        let mut waiting: Vec<(u8, String)> = Vec::new();
        let mut gap = false;
        for (i, kind) in self.kinds.iter().enumerate() {
            match kind {
                Line::Blank => gap = true,
                Line::Aside => {}
                Line::Heading(n) => {
                    waiting.retain(|(w, _)| w < n);
                    if !own_title(i) {
                        let more = deeper.min(6 - *n as usize);
                        waiting.push((*n, format!("{}{}", "#".repeat(more), self.lines[i].trim())));
                    }
                }
                Line::Of(e) => {
                    let e = &self.entries[*e];
                    if e.blank {
                        continue;
                    }
                    let line = match instead(&e.text) {
                        Some(note) if i == e.first => format!("{}{note}", if e.lead.is_empty() { &e.pad } else { &e.lead }),
                        Some(_) => continue,
                        None => self.lines[i].trim_end().to_string(),
                    };
                    for (_, h) in waiting.drain(..) {
                        if !out.is_empty() {
                            out.push(String::new());
                        }
                        out.push(h);
                        gap = true;
                    }
                    if gap && !out.is_empty() {
                        out.push(String::new());
                    }
                    gap = false;
                    out.push(line);
                }
            }
        }
        out.join("\n")
    }

    // ---------------------------------------------------------- finding

    /// The entry that has `piece` in it.
    fn find(&self, piece: &str) -> Result<usize, String> {
        let piece = compose(piece);
        let piece = piece.trim();
        let piece = piece[lead_of(piece).unwrap_or(0)..].trim();
        let low = fold(piece);
        if !low.chars().any(char::is_alphanumeric) {
            return Err("old_text is empty: give a piece of the entry as it is written now".into());
        }
        // The whole entry first: a short one may also be a piece of a longer one.
        let tries: [&dyn Fn(&Entry) -> bool; 4] = [&|e: &Entry| e.text == piece, &|e: &Entry| fold(&e.text) == low, &|e: &Entry| e.text.contains(piece), &|e: &Entry| fold(&e.text).contains(&low)];
        for hit in tries {
            let found: Vec<(usize, &Entry)> = self.filled().filter(|(_, e)| hit(e)).collect();
            let Some((first, e)) = found.first() else { continue };
            // The same entry twice: the first will do.
            if found.iter().all(|(_, x)| fold(&x.text) == fold(&e.text)) {
                return Ok(*first);
            }
            let shown: Vec<String> = found.iter().take(5).map(|(_, e)| format!("\"{}\"", clip(&e.text, 80))).collect();
            return Err(format!("\"{}\" is in {} entries: {}. Give a longer piece that only one of them has", clip(piece, 80), found.len(), shown.join("; ")));
        }
        let mut near: Vec<(f32, &Entry)> = self.filled().map(|(_, e)| (self.overlap(piece, &e.text), e)).filter(|(s, _)| *s >= 0.3).collect();
        near.sort_by(|a, b| b.0.total_cmp(&a.0));
        let hint = if near.is_empty() { String::new() } else { format!(". Closest: {}", near.iter().take(3).map(|(_, e)| format!("\"{}\"", clip(&e.text, 160))).collect::<Vec<_>>().join("; ")) };
        Err(format!("no entry has \"{}\" in it{hint}. Copy old_text from the entry itself", clip(piece, 80)))
    }

    /// Share of the words of `piece` that `text` has.
    fn overlap(&self, piece: &str, text: &str) -> f32 {
        let (p, t) = (words(piece), words(text));
        if p.is_empty() {
            return 0.0;
        }
        p.iter().filter(|w| t.contains(w)).count() as f32 / p.len() as f32
    }

    fn twin(&self, text: &str, but: Option<usize>) -> bool {
        let key = same_key(text);
        self.filled().any(|(i, e)| Some(i) != but && same_key(&e.text) == key)
    }

    /// This is said here already.
    pub fn has(&self, text: &str) -> bool {
        self.twin(text, None)
    }

    // --------------------------------------------------------- changing

    /// Adds one entry (see [`entries_of`]).
    pub fn add(&mut self, entry: &str) -> Result<Change, String> {
        let text = one_line(entry);
        if text.is_empty() {
            return Err("content is empty: say what is to be remembered".into());
        }
        if self.twin(&text, None) {
            return Ok(Change::Same(text));
        }
        check_length(&text)?;
        let bullet = |text: &str| format!("- {text}");
        if self.untouched() {
            let mut lines: Vec<String> = Vec::new();
            if !self.title.is_empty() {
                lines.extend([self.title.clone(), String::new()]);
            }
            lines.push(bullet(&text));
            self.lines = lines;
        } else if let Some(last) = self.filled().last().map(|(i, _)| i) {
            // Below the last entry, or rather its outermost parent.
            let mut top = last;
            while let Some(p) = self.entries[top].parent {
                top = p;
            }
            let end = self.entries[top].end;
            let sections: HashSet<usize> = self.filled().filter_map(|(_, e)| self.section_of(e.first)).collect();
            let here = self.section_of(self.entries[top].first);
            let in_new = here.is_some_and(|h| fold(self.lines[h].trim_start_matches(['#', ' '])) == fold(NEW_SECTION));
            let e = &self.entries[top];
            if sections.len() >= 2 && !in_new {
                let level = here.map_or(2, |h| self.lines[h].trim().bytes().take_while(|b| *b == b'#').count());
                self.lines.splice(end..end, [String::new(), format!("{} {NEW_SECTION}", "#".repeat(level)), String::new(), bullet(&text)]);
            } else if e.lead.trim_start().starts_with(['-', '*', '+', '•']) {
                let line = format!("{}{text}", e.lead);
                self.lines.insert(end, line);
            } else {
                self.lines.splice(end..end, [String::new(), bullet(&text)]);
            }
        } else {
            self.lines.extend([String::new(), bullet(&text)]);
        }
        self.rescan();
        Ok(Change::Added(text))
    }

    /// The heading (below level 1) a line stands under.
    fn section_of(&self, line: usize) -> Option<usize> {
        (0..line).rev().find(|i| matches!(self.kinds[*i], Line::Heading(n) if n >= 2))
    }

    /// Puts `content` in the place of `old`, a piece of one entry; the rest of
    /// the entry stays. Models also send the whole new entry with only a piece
    /// of the old one: when `content` repeats what stands around the piece, it
    /// replaces all of it.
    pub fn replace(&mut self, old: &str, content: &str) -> Result<Change, String> {
        let new = one_line(content);
        if new.is_empty() {
            return Err("content is empty. To shorten an entry, give a longer piece as old_text and the shorter text as content; to delete the entry, use remove".into());
        }
        let i = self.find(old)?;
        let before = self.entries[i].text.clone();
        let old = compose(old);
        let old = old.trim();
        let old = old[lead_of(old).unwrap_or(0)..].trim();
        let (a, b) = place_in(&before, old).map_err(|n| format!("\"{}\" stands {n} times in that entry: give a longer piece, so that it is clear which one is meant", clip(old, 80)))?;
        let rest = words(&format!("{} {}", &before[..a], &before[b..]));
        let in_new = words(&new);
        let repeated = rest.iter().filter(|w| in_new.contains(w)).count();
        let mut after = if rest.len() >= 2 && repeated * 10 >= rest.len() * 7 { new } else { format!("{}{new}{}", &before[..a], &before[b..]) };
        // Half of a bold piece was replaced.
        let odd = |t: &str| t.matches("**").count() % 2 == 1;
        if odd(&after) && !odd(&before) {
            after = after.replace("**", "");
        }
        if after == before {
            return Err("that changes nothing: the entry reads the same afterwards".into());
        }
        if self.twin(&after, Some(i)) {
            return Err(format!("another entry says this already (\"{}\"): remove this one instead", clip(&after, 120)));
        }
        if after.chars().count() > before.chars().count() {
            check_length(&after)?;
        }
        let e = &self.entries[i];
        let first = if e.lead.is_empty() { &e.pad } else { &e.lead };
        let lines: Vec<String> = after.split('\n').enumerate().map(|(n, l)| if l.is_empty() { String::new() } else { format!("{}{l}", if n == 0 { first } else { &e.pad }) }).collect();
        self.lines.splice(e.first..e.own, lines);
        self.rescan();
        Ok(Change::Replaced { before, after })
    }

    /// Removes the entry that has `old` in it, with what is nested below.
    pub fn remove(&mut self, old: &str) -> Result<Change, String> {
        let i = self.find(old)?;
        let (first, end) = (self.entries[i].first, self.entries[i].end);
        let gone: Vec<String> = self.filled().filter(|(_, e)| e.first >= first && e.first < end).map(|(_, e)| e.text.clone()).collect();
        self.lines.drain(first..end);
        let empty = |l: Option<&String>| l.is_none_or(|l| l.trim().is_empty());
        if first > 0 && first < self.lines.len() && empty(self.lines.get(first - 1)) && empty(self.lines.get(first)) {
            self.lines.remove(first);
        }
        self.rescan();
        Ok(Change::Removed(gone))
    }
}

fn check_length(text: &str) -> Result<(), String> {
    let n = text.chars().count();
    if n <= MAX_ENTRY {
        return Ok(());
    }
    Err(format!("the entry has {n} characters, {MAX_ENTRY} at most: keep the fact, leave out the detail (a long text belongs in a file; remember where it is)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = "# Long-term Memory\n\nThis file stores important information.\n\n## User Information\n\n(Important facts about the user)\n\n## Preferences\n\n- [ ] Brief\n- \n\n---\n\n*This file is automatically updated.*\n";

    fn notes(raw: &str) -> Notes {
        Notes::parse(raw, TEMPLATE)
    }

    #[test]
    fn any_markdown_is_read_and_kept() {
        let raw = "---\ntitle: x\n---\n# Mine\r\nFree text over\r\ntwo lines.\r\n\r\n## Work\r\n* **PUNI**: an assistant\r\n  in Rust\r\n  - repo: C:\\agent\r\n    - branch main\r\n  - build: cargo\r\n\r\n  still about PUNI\r\n\r\n1. first\r\n2) second\r\n<!-- a note\r\n- not an entry -->\r\n```\r\n- code, no bullet\r\n```\r\n\r\n| a | b |\r\n|---|---|\r\n";
        let n = notes(raw);
        assert_eq!(
            n.list(),
            [
                "Free text over\ntwo lines.",
                "**PUNI**: an assistant\nin Rust",
                "repo: C:\\agent",
                "branch main",
                "build: cargo",
                "still about PUNI",
                "first",
                "second",
                "```\n- code, no bullet\n```",
                "| a | b |\n|---|---|",
            ]
        );
        // Nothing is lost or changed by reading and writing.
        assert_eq!(n.text(), raw.replace("\r\n", "\n").replace('\n', "\r\n"));
    }

    #[test]
    fn the_template_says_nothing() {
        let n = notes(TEMPLATE);
        assert!(n.untouched() && n.list().is_empty());
        assert_eq!(n.shown(), "");
        // Filled in here and there: only that is seen.
        let n = notes(&TEMPLATE.replace("(Important facts about the user)", "Lives in Hà Nội").replace("- [ ] Brief", "- [x] Brief"));
        assert!(!n.untouched());
        assert_eq!(n.shown(), "## User Information\n\nLives in Hà Nội\n\n## Preferences\n\n- [x] Brief");
        assert_eq!(n.render(true, |_| None), "### User Information\n\nLives in Hà Nội\n\n### Preferences\n\n- [x] Brief");
        assert_eq!(n.size(), n.shown().chars().count());
    }

    #[test]
    fn the_first_entry_replaces_the_empty_form() {
        let mut n = notes(TEMPLATE);
        n.add("- Likes tea").unwrap();
        n.add("Works from home").unwrap();
        assert_eq!(n.text(), "# Long-term Memory\n\n- Likes tea\n- Works from home\n");
        let mut n = Notes::parse("", "");
        n.add("x1").unwrap();
        assert_eq!(n.text(), "- x1\n");
    }

    #[test]
    fn new_entries_do_not_land_under_a_foreign_heading() {
        let mut n = notes("# M\r\n\r\n## Food\r\n\r\n* tea\r\n  * green\r\n\r\n## Work\r\n\r\n* Rust\r\n\r\n---\r\n\r\n*This file is automatically updated.*\r\n");
        n.add("one").unwrap();
        n.add("two").unwrap();
        assert_eq!(n.text(), "# M\r\n\r\n## Food\r\n\r\n* tea\r\n  * green\r\n\r\n## Work\r\n\r\n* Rust\r\n\r\n## Notes\r\n\r\n- one\r\n- two\r\n\r\n---\r\n\r\n*This file is automatically updated.*\r\n");
        // One list: at its end, with its own bullet, below what is nested.
        let mut n = notes("* a\n  * a1\n");
        n.add("b").unwrap();
        assert_eq!(n.text(), "* a\n  * a1\n* b\n");
        // Free text only, or only headings of the user's own.
        let mut n = notes("Just a paragraph.");
        n.add("b").unwrap();
        assert_eq!(n.text(), "Just a paragraph.\n\n- b\n");
        let mut n = notes("# Sổ tay\n## Nhà\n");
        n.add("b").unwrap();
        assert_eq!(n.text(), "# Sổ tay\n## Nhà\n\n- b\n");
    }

    #[test]
    fn doubles_are_not_added_but_small_differences_count() {
        let mut n = notes("- User prefers **tea**.\n- Time zone GMT+7\n");
        assert_eq!(n.add("user  prefers tea").unwrap(), Change::Same("user prefers tea".into()));
        assert!(matches!(n.add("Time zone GMT-7").unwrap(), Change::Added(_)));
        assert!(matches!(n.add("User prefers no tea").unwrap(), Change::Added(_)));
        assert_eq!(n.list().len(), 4);
        assert!(n.add(" \u{200B}- ").is_err());
        assert!(n.add(&"dài ".repeat(400)).unwrap_err().contains("1000 at most"));
    }

    #[test]
    fn several_bullets_are_several_entries() {
        assert_eq!(entries_of("## Preferences\n- likes tea\n- short answers,\n  please\n\nHome:\n1. Hà Nội"), ["likes tea", "short answers, please", "Hà Nội"]);
        assert_eq!(entries_of("One fact\nover two lines"), ["One fact over two lines"]);
        assert_eq!(entries_of("# Title"), ["Title"]);
        assert!(entries_of(" \n - \n").is_empty());
    }

    #[test]
    fn a_piece_finds_its_entry() {
        let mut n = notes("- Tên là “Quynh” — làm thiết kế\n- Dùng `cargo build` để build\n- Dùng `cargo test` để test\n");
        // Straight quotes, a plain dash, other capitals, letters typed apart.
        assert_eq!(n.replace("tên là \"quynh\" - làm thi\u{0065}\u{0302}\u{0301}t kế", "Tên là Quynh, làm lập trình").unwrap(), Change::Replaced { before: "Tên là “Quynh” — làm thiết kế".into(), after: "Tên là Quynh, làm lập trình".into() });
        let e = n.remove("cargo").unwrap_err();
        assert!(e.contains("is in 2 entries") && e.contains("cargo test"), "{e}");
        let e = n.remove("dùng cargo để chạy ứng dụng").unwrap_err();
        assert!(e.contains("no entry has") && e.contains("Closest: \"Dùng"), "{e}");
        assert!(n.remove(" - ").unwrap_err().contains("old_text is empty"));
        // The same entry twice is no riddle.
        let mut n = notes("- a b c\n- A b c\n- d\n");
        n.remove("a b").unwrap();
        assert_eq!(n.text(), "- A b c\n- d\n");
    }

    #[test]
    fn replace_keeps_the_rest_of_the_entry() {
        let mut n = notes("- Prefers tea in the evening\n  and coffee at work\n");
        n.replace("tea", "herbal tea").unwrap();
        assert_eq!(n.text(), "- Prefers herbal tea in the evening\n  and coffee at work\n");
        // A piece, with the whole new entry as content.
        let mut n = notes("- User prefers tea in the evening\n");
        n.replace("prefers tea", "User prefers coffee in the evening").unwrap();
        assert_eq!(n.text(), "- User prefers coffee in the evening\n");
        let mut n = notes("- đi bộ, đi bơi\n- khác\n");
        assert!(n.replace("đi", "chạy").unwrap_err().contains("2 times"));
        assert!(n.replace("khác", "khác").unwrap_err().contains("changes nothing"));
        assert!(n.replace("khác", "Đi bộ, đi bơi").unwrap_err().contains("another entry says this"));
        assert!(n.replace("khác", " ").unwrap_err().contains("use remove"));
        // An indented paragraph keeps its indentation.
        let mut n = notes("- a\n\n  note one\n  note two\n- b\n");
        n.replace("note one", "note 1").unwrap();
        assert_eq!(n.text(), "- a\n\n  note 1\n  note two\n- b\n");
    }

    #[test]
    fn removing_takes_what_is_nested_and_leaves_the_heading() {
        let mut n = notes("## A\n\n- one\n  - sub\n\n- two\n\n## B\n\n- three\n");
        assert_eq!(n.remove("one").unwrap(), Change::Removed(vec!["one".into(), "sub".into()]));
        assert_eq!(n.text(), "## A\n\n- two\n\n## B\n\n- three\n");
        n.remove("two").unwrap();
        n.remove("three").unwrap();
        assert_eq!(n.text(), "## A\n\n## B\n");
        assert_eq!(n.shown(), "");
        let mut n = notes("- a\n  - a1\n  - a2\n- b\n");
        n.remove("a1").unwrap();
        assert_eq!(n.text(), "- a\n  - a2\n- b\n");
    }

    #[test]
    fn an_entry_can_be_left_out_of_what_is_shown() {
        let n = notes("- fine\n- bad\n  line\n  - below\n");
        let seen = n.render(true, |t| t.starts_with("bad").then(|| "[left out]".to_string()));
        assert_eq!(seen, "- fine\n- [left out]\n  - below");
    }
}
