//! Which shell a command is for, and the command as that shell should get it.
//!
//! Models write Bash far more surely than Windows PowerShell 5.1, so Git Bash
//! runs everything when it is installed. Only what is clearly PowerShell
//! (cmdlets, `$env:`, `$_`, `dir`, `del`, a `.ps1`) goes to PowerShell (7 when
//! there is one), and cmd.exe's own syntax to cmd.exe. Without Git Bash
//! PowerShell runs the rest; for 5.1, which knows no `&&` and `||`, chains are
//! rewritten.
//!
//! What a command turns into on the way ([`as_run`]) is also what
//! `command_risk` reads: approvals and the owner's rules judge the command that
//! runs, not the one that was written.

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::coding::check_commands;
use crate::coding::command_risk::{self, Dialect};
use crate::coding::hooks::first_place;
use crate::exec_sessions::ShellKind;
use crate::tools::shell_env::{shells, Shells};

#[derive(Debug, Clone, PartialEq)]
pub struct Picked {
    pub kind: ShellKind,
    /// The command as that shell should get it.
    pub command: String,
    /// The shell's name for the result, when the model did not ask for one.
    pub note: Option<&'static str>,
}

impl Picked {
    pub fn dialect(&self) -> Dialect {
        dialect(&self.kind)
    }
}

pub fn dialect(kind: &ShellKind) -> Dialect {
    match kind {
        ShellKind::Bash(_) => Dialect::Posix,
        ShellKind::Cmd => Dialect::Cmd,
        _ => Dialect::PowerShell,
    }
}

fn pattern(re: &str) -> Regex {
    Regex::new(re).expect("pattern")
}

// ------------------------------------------------------- reading a command

/// What a character of a command line is, read the way Bash does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    /// Command text, also inside `$( )`.
    Code,
    /// Something special that a backslash made plain: `\;`, `\ `.
    Escaped,
    /// A backslash and a line break: the command goes on.
    Join,
    Quoted,
    /// The body of a heredoc with its closing tag.
    Heredoc,
    Comment,
}

/// Stands for a character that is not command text.
pub(super) const HIDDEN: char = '\u{1}';

/// Behind the line breaks at `i` that a backslash takes away.
fn past_joins(text: &[char], mut i: usize) -> usize {
    while text.get(i) == Some(&'\\') && text.get(i + 1) == Some(&'\n') {
        i += 2;
    }
    i
}

/// Where a calculation ends that begins at `i` (`$((`, `((`, `$[`), or a
/// `${…}`: a `<<` in it moves bits, and no here-document begins there.
pub(crate) fn calculation(text: &[char], i: usize) -> Option<usize> {
    /// Nobody writes a longer one, and thousands of open parentheses would
    /// take their time.
    const LONGEST: usize = 2_000;
    let i = i + usize::from(text.get(i) == Some(&'$'));
    let (open, close) = match text.get(i)? {
        '(' if text.get(i + 1) == Some(&'(') => ('(', ')'),
        '[' => ('[', ']'),
        '{' => ('{', '}'),
        _ => return None,
    };
    let mut depth = 0;
    for (n, c) in text.iter().enumerate().skip(i).take(LONGEST) {
        if *c == open {
            depth += 1;
        } else if *c == close {
            depth -= 1;
            // `((a); b)` is a shell in a shell: a calculation ends with `))`.
            if open == '(' && depth == 1 && text.get(n + 1) != Some(&')') {
                return None;
            }
            if depth == 0 {
                return Some(n + 1);
            }
        }
    }
    None
}

/// The next backquote from `i` on: whatever began between two of them, a quote
/// or a here-document, ends there.
pub(crate) fn next_tick(text: &[char], mut i: usize) -> Option<usize> {
    while let Some(c) = text.get(i).filter(|c| **c != '`') {
        i += if *c == '\\' { 2 } else { 1 };
    }
    (i < text.len()).then_some(i)
}

/// A here-document a command line of Bash begins: `<<EOF`, `<<-'EOF'`. All who
/// read Bash go by this: where one of them sees the end too early, text is
/// changed on its way into a file, and where it is seen too late, commands are
/// judged by nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HereDoc {
    /// The line that ends it.
    word: String,
    /// `<<-`: tabs in front of a line are not part of it.
    tabs: bool,
    /// The word is quoted: the text is taken as it stands.
    pub(crate) literal: bool,
}

/// Where the text of a [`HereDoc`] ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HereEnd {
    /// The text goes up to here,
    pub(crate) text: usize,
    /// and here the command goes on.
    pub(crate) next: usize,
    /// No line is the word and nothing else, this one was only meant to be it
    /// (`  EOF`). To Bash all that follows is text, too.
    pub(crate) loose: bool,
}

impl HereDoc {
    /// The one whose `<<` ends before `i`, and where its word ends.
    pub(crate) fn read(text: &[char], i: usize) -> Option<(Self, usize)> {
        let mut i = past_joins(text, i);
        let tabs = text.get(i) == Some(&'-');
        i = past_joins(text, i + usize::from(tabs));
        while matches!(text.get(i), Some(' ' | '\t')) {
            i = past_joins(text, i + 1);
        }
        let (mut word, mut literal) = (String::new(), false);
        let mut quote = None;
        while let Some(&c) = text.get(i) {
            let next = text.get(i + 1).copied();
            match (quote, c) {
                (None | Some('"'), '\\') if next == Some('\n') => i += 1,
                (Some(q), _) if c == q => quote = None,
                (Some('"'), '\\') if matches!(next, Some('$' | '`' | '"' | '\\')) => {
                    word.extend(next);
                    i += 1;
                }
                (Some(_), _) => word.push(c),
                // `$'EOF'`: one more way to quote it.
                (None, '$') if matches!(next, Some('\'' | '"')) => {}
                (None, '\'' | '"') => (quote, literal) = (Some(c), true),
                (None, '\\') => {
                    literal = true;
                    word.extend(next);
                    i += 1;
                }
                (None, _) if c.is_whitespace() || ";|&<>()`".contains(c) => break,
                (None, _) => word.push(c),
            }
            i += 1;
        }
        (quote.is_none() && (literal || !word.is_empty())).then_some((HereDoc { word, tabs, literal }, i.min(text.len())))
    }

    /// Where the line at `i` ends. In a text Bash fills in, a backslash takes
    /// the line break away.
    fn line(&self, text: &[char], mut i: usize) -> usize {
        while let Some(c) = text.get(i).filter(|c| **c != '\n') {
            i += if *c == '\\' && !self.literal { 2 } else { 1 };
        }
        i.min(text.len())
    }

    /// Where the word ends in a line at `i` that begins with it.
    fn behind_word(&self, text: &[char], i: usize) -> Option<usize> {
        let on = |i: usize| if self.literal { i } else { past_joins(text, i) };
        let mut i = on(i);
        while self.tabs && text.get(i) == Some(&'\t') {
            i = on(i + 1);
        }
        for w in self.word.chars() {
            if text.get(i) != Some(&w) {
                return None;
            }
            i = on(i + 1);
        }
        Some(i)
    }

    /// Where the text ends that begins at `from`; `None` when no line could be
    /// meant for its end. `close`: what ends the `$( )` it stands in.
    pub(crate) fn end(&self, text: &[char], from: usize, close: Option<char>) -> Option<HereEnd> {
        let mut loose = None;
        let mut at = from;
        while at < text.len() {
            let line = self.line(text, at);
            let next = (line + 1).min(text.len());
            if let Some(word) = self.behind_word(text, at) {
                let rest = &text[word.min(line)..line];
                if matches!(rest, [] | ['\r']) {
                    return Some(HereEnd { text: at, next, loose: false });
                }
                // `EOF)`: Bash takes that as well, and what stands behind the
                // word is command text again.
                if close == Some(')') && rest.contains(&')') {
                    return Some(HereEnd { text: at, next: word, loose: false });
                }
            }
            if loose.is_none() && text[at..line].iter().collect::<String>().trim() == self.word {
                loose = Some(HereEnd { text: at, next, loose: true });
            }
            at = next;
        }
        loose
    }

    /// The text as the command gets it, but for what Bash fills in.
    pub(crate) fn text(&self, raw: &[char]) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut fresh = true;
        let mut i = 0;
        while let Some(&c) = raw.get(i) {
            i += 1;
            if c == '\\' && !self.literal {
                let next = raw.get(i);
                if next != Some(&'\n') {
                    out.push(c);
                    out.extend(next);
                }
                i += 1;
                fresh = false;
            } else if !(fresh && self.tabs && c == '\t') {
                out.push(c);
                fresh = c == '\n';
            }
        }
        out
    }
}

pub(super) struct Lexed {
    pub(super) text: Vec<char>,
    zones: Vec<Zone>,
    /// Outermost double-quoted strings, with their quotes.
    strings: Vec<Range<usize>>,
    /// Quoted paths that end in a backslash (`"C:\new\"`): Bash would read
    /// `\"` and miss the end of the string.
    folders: Vec<Range<usize>>,
    /// Backslashes in front of a line break that Bash does not see, also those
    /// in strings.
    joins: Vec<usize>,
    /// From here on it is text to Bash: a here-document has no proper end.
    /// Nothing is changed there.
    pub(super) sure: usize,
    /// Every quote and every `$(` in a string was closed.
    pub(super) whole: bool,
}

impl Lexed {
    /// A command of Bash.
    pub(super) fn new(cmd: &str) -> Self {
        Self::lex(cmd, true)
    }

    /// A command whose shell nobody knows yet: only behind a blank a backslash
    /// at the end of a line is no part of a path.
    fn of_any_shell(cmd: &str) -> Self {
        Self::lex(cmd, false)
    }

    fn lex(cmd: &str, bash: bool) -> Self {
        let text: Vec<char> = cmd.chars().collect();
        let mut l = Lexed { zones: vec![Zone::Code; text.len()], sure: text.len(), text, strings: Vec::new(), folders: Vec::new(), joins: Vec::new(), whole: true };
        l.read(bash);
        l
    }

    fn at(&self, i: usize) -> Option<char> {
        self.text.get(i).copied()
    }

    /// `cd C:\new\` at the end of a line, the last backslash at `i`: nobody goes
    /// on in the middle of such a path. So the line ends there, and Bash sees it
    /// that way, too, once [`slashes`] has been at the word.
    fn ends_a_path(&self, i: usize) -> bool {
        let stops = |n: &usize| self.text[*n].is_whitespace() && (*n == 0 || self.text[*n - 1] != '\\') || "=,;|&<>()\"'`".contains(self.text[*n]);
        let from = (0..i).rev().find(stops).map_or(0, |n| n + 1);
        let word = &self.text[from..=i];
        if matches!(word, [d, ':', '\\', ..] if d.is_ascii_alphabetic()) || matches!(word, ['\\', '\\', n, ..] if n.is_alphanumeric()) {
            return true;
        }
        // `cp a.txt dist\`, and a command in the next line: Bash would make one
        // word of the two, `distls`.
        let name = word.len() > 1 && word[0] != '-' && word.iter().all(|c| c.is_alphanumeric() || "_@.~$%-\\".contains(*c)) && from > 0 && self.text[from - 1].is_whitespace();
        if !name || !self.at(i + 2).is_some_and(char::is_alphanumeric) {
            return false;
        }
        let line = (0..from).rev().find(|n| "\n;|&(".contains(self.text[*n])).map_or(0, |n| n + 1);
        let head: String = self.text[line..from].iter().skip_while(|c| c.is_whitespace()).take_while(|c| !c.is_whitespace()).collect();
        FILES.contains(&head.to_ascii_lowercase().as_str())
    }

    /// `"C:\new\"` at `i`: where it ends.
    fn folder(&self, i: usize) -> Option<usize> {
        if !self.at(i + 1)?.is_ascii_alphabetic() || self.at(i + 2)? != ':' || self.at(i + 3)? != '\\' {
            return None;
        }
        let end = (i + 1..self.text.len()).find(|n| matches!(self.text[*n], '"' | '\'' | '$' | '`' | '\n'))?;
        let closes = self.text[end] == '"' && self.text[end - 1] == '\\' && self.at(end + 1).is_none_or(|n| n.is_whitespace() || matches!(n, ';' | '&' | '|' | ')'));
        closes.then_some(end + 1)
    }

    fn read(&mut self, bash: bool) {
        // Open double quotes (`None`) and `$( )` with the depth of their parentheses.
        let mut open: Vec<Option<usize>> = Vec::new();
        // Here-documents whose text is still to come, and calculations with
        // their end: each with how much was open around it.
        let mut docs: Vec<(usize, HereDoc)> = Vec::new();
        let mut sums: Vec<(usize, usize)> = Vec::new();
        let mut ticks = false;
        let mut string = 0;
        let mut i = 0;
        while let Some(c) = self.at(i) {
            if let Some(None) = open.last() {
                match c {
                    '"' => {
                        self.zones[i] = Zone::Quoted;
                        open.pop();
                        if !open.contains(&None) {
                            self.strings.push(string..i + 1);
                        }
                    }
                    '$' if self.at(i + 1) == Some('(') => {
                        self.zones[i] = Zone::Quoted;
                        open.push(Some(1));
                        sums.extend(calculation(&self.text, i).map(|end| (open.len(), end)));
                        i += 1;
                    }
                    '\\' => {
                        self.zones[i] = Zone::Quoted;
                        if self.at(i + 1) == Some('\n') {
                            self.joins.push(i);
                        }
                        i += 1;
                        if i < self.text.len() {
                            self.zones[i] = Zone::Quoted;
                        }
                    }
                    _ => self.zones[i] = Zone::Quoted,
                }
                i += 1;
                continue;
            }
            // (A line break Bash does not see is no neighbour.)
            let mut b = i;
            while b > 1 && self.zones[b - 1] == Zone::Join {
                b -= 2;
            }
            let before = b.checked_sub(1).and_then(|b| self.at(b));
            match c {
                '\\' => {
                    match self.at(i + 1) {
                        Some('\n') if before.is_some_and(|b| b == ' ' || b == '\t') || bash && !self.ends_a_path(i) => {
                            self.joins.push(i);
                            self.zones[i..i + 2].fill(Zone::Join);
                        }
                        Some('\n') => {
                            i += 1;
                            continue;
                        }
                        Some(n) if n.is_whitespace() || ";|&<>(){}\"'#$`!".contains(n) => self.zones[i + 1] = Zone::Escaped,
                        _ => {}
                    }
                    i += 2;
                    continue;
                }
                '\'' => {
                    let escapes = before == Some('$');
                    let mut n = i + 1;
                    while self.at(n).is_some_and(|x| x != '\'') {
                        n += if escapes && self.text[n] == '\\' { 2 } else { 1 };
                    }
                    self.whole &= n < self.text.len();
                    let end = (n + 1).min(self.text.len());
                    self.zones[i..end].fill(Zone::Quoted);
                    i = end;
                    continue;
                }
                '"' => {
                    if let Some(end) = self.folder(i) {
                        self.zones[i..end].fill(Zone::Quoted);
                        self.folders.push(i..end);
                        i = end;
                        continue;
                    }
                    self.zones[i] = Zone::Quoted;
                    if !open.contains(&None) {
                        string = i;
                    }
                    open.push(None);
                }
                '#' if before.is_none_or(|b| b.is_whitespace() || matches!(b, ';' | '&' | '|' | '(')) => {
                    while self.at(i).is_some_and(|x| x != '\n') {
                        self.zones[i] = Zone::Comment;
                        i += 1;
                    }
                    continue;
                }
                '<' => {
                    let second = past_joins(&self.text, i + 1);
                    if self.at(second) == Some('<') {
                        let third = past_joins(&self.text, second + 1);
                        let text = self.at(third) == Some('<');
                        let counts = || sums.iter().any(|(level, end)| *level == open.len() && i < *end);
                        if !text && !counts() {
                            docs.extend(HereDoc::read(&self.text, second + 1).map(|(doc, _)| (open.len(), doc)));
                        }
                        let last = if text { third } else { second };
                        for j in (i..last).filter(|j| self.text[*j] == '\\') {
                            self.joins.push(j);
                            self.zones[j..j + 2].fill(Zone::Join);
                        }
                        i = last;
                    }
                }
                '\n' => {
                    // The texts this line has announced. (One inside of `$( )`
                    // ends no line around it.)
                    let level = open.len();
                    let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut docs).into_iter().partition(|(l, _)| *l >= level);
                    docs = later;
                    i += 1;
                    let tick = if ticks && level == 0 { next_tick(&self.text, i) } else { None };
                    for (_, doc) in now {
                        let end = match tick {
                            Some(t) => doc.end(&self.text[..t], i, None).filter(|e| !e.loose).or(Some(HereEnd { text: t, next: t, loose: false })),
                            None => doc.end(&self.text, i, (level > 0).then_some(')')),
                        };
                        if end.is_none_or(|e| e.loose) {
                            self.sure = self.sure.min(i);
                        }
                        let Some(end) = end else { break };
                        // (The line break behind it is one between commands.)
                        let to = if end.next > i && self.text[end.next - 1] == '\n' { end.next - 1 } else { end.next };
                        self.zones[i..to].fill(Zone::Heredoc);
                        i = end.next;
                    }
                    continue;
                }
                '$' if matches!(self.at(i + 1), Some('{' | '[')) => sums.extend(calculation(&self.text, i).map(|end| (open.len(), end))),
                '`' => ticks = !ticks,
                '(' => {
                    if matches!(before, Some('$' | '<' | '>')) {
                        open.push(Some(1));
                    } else if let Some(Some(depth)) = open.last_mut() {
                        *depth += 1;
                    }
                    sums.extend(calculation(&self.text, i).map(|end| (open.len(), end)));
                }
                ')' => {
                    if let Some(Some(depth)) = open.last_mut() {
                        *depth -= 1;
                        if *depth == 0 {
                            open.pop();
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.whole &= !open.contains(&None);
    }

    /// The command with everything that is not command text blanked, character
    /// by character. `outer`: what stands inside a double-quoted string is
    /// blanked too when it is a command of its own.
    pub(super) fn code(&self, outer: bool) -> Vec<char> {
        let mut out: Vec<char> = self
            .text
            .iter()
            .zip(&self.zones)
            .map(|(c, z)| match z {
                Zone::Code => *c,
                Zone::Quoted | Zone::Escaped => HIDDEN,
                Zone::Join => ' ',
                _ if *c == '\n' => '\n',
                _ => ' ',
            })
            .collect();
        if outer {
            for s in &self.strings {
                out[s.clone()].fill(HIDDEN);
            }
        }
        out
    }

    fn slice(&self, r: &Range<usize>) -> String {
        self.text[r.clone()].iter().collect()
    }
}

/// One simple command of a line: where its words stand.
#[derive(Debug)]
struct Part {
    words: Vec<Range<usize>>,
    piped: bool,
    /// It runs inside a word of another command: `$(…)`, `<(…)`. Where that
    /// bracket stands.
    inner: Option<usize>,
}

/// The simple commands of blanked command text in their order, with words like
/// `then` and `NAME=value` in front taken off. A `$(…)` is a part of the word
/// it stands in, and what follows it belongs to the command around it.
fn parts(code: &[char]) -> Vec<Part> {
    split(code, false)
}

/// [`parts`]. `power`: of PowerShell, to which every `( … )` and `{ … }` is a
/// word of the command around it.
fn split(code: &[char], power: bool) -> Vec<Part> {
    /// A command that is being read.
    #[derive(Default)]
    struct Open {
        words: Vec<Range<usize>>,
        from: Option<usize>,
        piped: bool,
        /// Parentheses inside it that are no `$(`.
        depth: u32,
    }
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    let mut out: Vec<Part> = Vec::new();
    let mut end = |cur: &mut Open, at: usize, inner: Option<usize>| {
        cur.words.extend(cur.from.take().map(|f| f..at));
        let skip = cur.words.iter().take_while(|w| matches!(text(w).as_str(), "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "time") || is_assignment(&text(w))).count();
        cur.words.drain(..skip.min(cur.words.len().saturating_sub(1)));
        if !cur.words.is_empty() {
            out.push(Part { words: std::mem::take(&mut cur.words), piped: cur.piped, inner });
        }
    };
    // `a |& b` is a pipe, `a || b` is none.
    let pipe = |i: usize| code.get(i) == Some(&'|') && code.get(i + 1) != Some(&'|') && (i == 0 || code[i - 1] != '|');
    let mut around: Vec<(Open, usize)> = Vec::new();
    let mut cur = Open::default();
    for i in 0..=code.len() {
        let c = code.get(i).copied().unwrap_or('\n');
        let next = code.get(i + 1).copied().unwrap_or(' ');
        let before = i.checked_sub(1).map(|b| code[b]);
        // (In a string its `$` is hidden.)
        if c == '(' && (power || matches!(before, Some('$' | HIDDEN | '<' | '>'))) || c == '{' && power {
            cur.from.get_or_insert(i);
            around.push((std::mem::take(&mut cur), i));
            continue;
        }
        if c == ')' && cur.depth == 0 || c == '}' && power {
            if let Some((outer, at)) = around.pop() {
                end(&mut cur, i, Some(at));
                cur = outer;
                continue;
            }
        }
        match c {
            '(' => cur.depth += 1,
            ')' => cur.depth = cur.depth.saturating_sub(1),
            _ => {}
        }
        let alone = c == '{' && next.is_whitespace() || c == '}' && cur.from.is_none();
        let redirect = c == '&' && (next == '>' || matches!(before, Some('>' | '<')));
        let ends = matches!(c, ';' | '|' | '&' | '\n' | '(' | ')') && !redirect || alone;
        if ends {
            end(&mut cur, i, around.last().map(|(_, at)| *at));
            cur.piped = pipe(i) || c == '&' && i > 0 && pipe(i - 1);
        } else if c.is_whitespace() {
            cur.words.extend(cur.from.take().map(|f| f..i));
        } else {
            cur.from.get_or_insert(i);
        }
    }
    while let Some((mut outer, _)) = around.pop() {
        end(&mut outer, code.len(), around.last().map(|(_, at)| *at));
    }
    out.sort_by_key(|p| p.words[0].start);
    out
}

/// The command a place belongs to: the last that began before it and is not
/// over by then.
fn owner(all: &[Part], at: usize) -> Option<&Part> {
    all.iter().rfind(|p| p.words[0].start <= at && (p.inner.is_none() || p.words.last().is_some_and(|w| at < w.end)))
}

/// `NAME=value`
pub(super) fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(n, _)| !n.is_empty() && !n.starts_with(|c: char| c.is_ascii_digit()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// A program's name without its folder and `.exe`.
pub(super) fn program(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word).to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

// ------------------------------------------------------------------- signs

/// `Get-ChildItem`; written small only with a noun PowerShell has.
pub(crate) fn is_cmdlet(word: &str) -> bool {
    static NAMED: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Z][A-Za-z]+-[A-Z][A-Za-z0-9]+$"));
    const VERBS: &[&str] = &[
        "get", "set", "new", "remove", "select", "where", "foreach", "write", "out", "test", "invoke", "start", "stop", "copy", "move", "rename", "import", "export", "convertto", "convertfrom", "format", "sort", "measure", "add", "clear", "join", "split", "resolve",
        "expand", "compress", "compare", "group", "tee", "wait", "restart", "read", "push", "pop",
    ];
    const NOUNS: &[&str] = &[
        "object", "item", "itemproperty", "content", "childitem", "path", "location", "host", "output", "error", "warning", "clixml", "webrequest", "restmethod", "expression", "command", "process", "service",
        "sleep", "date", "random", "variable", "member", "module", "job", "archive", "acl", "filehash", "ciminstance", "wmiobject", "nettcpconnection", "psdrive",
    ];
    const WHOLE: &[&str] = &["out-file", "out-string", "out-null", "convertto-json", "convertfrom-json", "convertfrom-csv", "import-csv", "export-csv", "format-table", "format-list"];
    NAMED.is_match(word) || word.to_ascii_lowercase().split_once('-').is_some_and(|(v, n)| VERBS.contains(&v) && NOUNS.contains(&n)) || WHOLE.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// Commands of PowerShell and cmd.exe that Git Bash does not have.
const WINDOWS_ONLY: &[&str] = &["cls", "gci", "gc", "sls", "iwr", "irm", "iex", "gi", "gp", "gcm", "gps", "spps", "saps", "ni", "ri", "rni", "ii", "sal", "cpi", "mi", "gal", "ac", "clc"];
/// Commands of cmd.exe and what they are called in Bash, for a line that is
/// Bash otherwise. (Bash has nothing like `ren`, see [`renaming`].)
const RENAMED: &[(&str, &str)] = &[("del", "rm"), ("erase", "rm"), ("copy", "cp"), ("move", "mv"), ("ren", "ren"), ("md", "mkdir"), ("rd", "rmdir")];
/// After a pipe these are PowerShell's, whatever they are elsewhere.
const PIPE_ONLY: &[&str] = &["rm", "cp", "mv", "kill", "select", "where", "foreach", "%", "?", "ft", "fl", "measure", "group", "oss"];
/// PowerShell's names for commands Bash has as well: their parameters tell.
const SHARED: &[&str] = &["ls", "dir", "rm", "rmdir", "cp", "mv", "cat", "type", "mkdir", "sort", "tee", "ps", "kill", "pwd", "cd", "curl", "wget", "start", "sleep", "diff"];
/// Programs that are handed text of another language.
const TAKES_CODE: &[&str] = &["powershell", "pwsh", "cmd", "node", "deno", "bun", "python", "python3", "py", "perl", "ruby", "php", "bash", "sh", "zsh", "ssh", "wsl", "docker", "awk", "sed", "jq", "psql", "sqlite3", "mysql"];

/// `/s`, `/s/q`, `/a:h`: a switch of cmd.exe.
static SWITCH: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/[A-Za-z?](?::\S*)?(?:/[A-Za-z])*$"));

/// How clearly a command is meant for PowerShell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Power {
    No,
    /// `copy a b`, `.\gradlew`: Bash can run it when the rest is Bash.
    Rather,
    Surely,
}

fn powershell(l: &Lexed) -> Power {
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| {
        pattern(&[
            r"(?i)\$env:|\$(?:psscriptroot|psversiontable|pshome|null|true|false)\b",
            // @{…}, @(…), [Type]::Member, [int]$x
            r"(?:^|[\s=;|(,])@[{(]|(?i:\[[a-z][\w.]*\]::)|(?m:^\s*\[[A-Za-z][\w.]*\]\s*[$(@\x01])",
            // & "C:\a.exe" (`a |& b` is a pipe of Bash)
            r"(?m:(?:^|[;{(]|&&|\|[ \t])[ \t]*&[ \t]+\S)",
            // $x = 1, $x.Length
            r"(?m:(?:^|[;{}(])[ \t]*(?:\[[\w.]+\][ \t]*)?\$[\w:.]+(?:\[[^\]]*\])?[ \t]*(?:[+\-*/]?=[^=~]|\.\w))",
            r"(?mi:(?:^|[;}{])[ \t]*(?:if|elseif|while|switch|foreach|for|param)[ \t]*\([^(])|(?mi:(?:^|[;}])[ \t]*(?:try|finally|catch|else|process)[ \t]*\{)",
            r"^\s*\([^$][\s\S]*\)\.[A-Za-z]",
            r"[ \t]`\r?\n|(?i:\s-(?:erroraction|literalpath)\b)",
        ]
        .join("|"))
    });
    static OPERATORS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?:\$[\w.]+|\)|\x01)\s+-(?:eq|ne|gt|lt|ge|le|like|notlike|match|notmatch|contains|replace|split|join|and|or)\s"));
    static PARAMETER: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^-(?:recurse|force|path|filter|name|file|directory|destination|include|exclude|itemtype|tail|totalcount|raw|encoding|property|descending|unique|confirm|whatif|usebasicparsing|uri|method|outfile|headers|body|seconds|milliseconds)$"));
    static TO_NOTHING: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)>\s*\$null\b"));
    // `@{u}`, `@{1}`: a hashtable would have a `=`.
    static OF_GIT: LazyLock<Regex> = LazyLock::new(|| pattern(r"@\{[\w.\x01-]+\}"));
    // "… $(…) …" for another program is that program's affair.
    let mut code = l.code(false);
    let outside = l.code(true);
    let owners = parts(&outside);
    let handed_over = |s: &Range<usize>| takes_code(&outside, &owners, s);
    for s in l.strings.iter().filter(|s| handed_over(s)) {
        code[s.clone()].fill(HIDDEN);
    }
    let all = parts(&code);
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    let names: Vec<String> = all.iter().map(|p| program(&text(&p.words[0]))).collect();
    let has = |n: &[&str]| names.iter().any(|p| n.contains(&p.as_str()));
    for (p, name) in all.iter().zip(&names) {
        let head = text(&p.words[0]);
        let args: Vec<String> = p.words[1..].iter().map(text).collect();
        let script = |w: &str| w.to_ascii_lowercase().ends_with(".ps1") && !w.contains(HIDDEN);
        if is_cmdlet(&head) || script(&head) || head == "." && args.first().is_some_and(|a| script(a)) || WINDOWS_ONLY.contains(&name.as_str()) && !head.contains(['/', '.']) && !args.iter().any(|a| SWITCH.is_match(a)) || p.piped && PIPE_ONLY.contains(&name.as_str()) {
            return Power::Surely;
        }
        if SHARED.contains(&name.as_str()) && args.iter().any(|a| PARAMETER.is_match(a)) {
            return Power::Surely;
        }
    }
    let plain: String = code.iter().collect();
    // `2>$null` alone is said in Bash's words instead.
    if SIGNS.is_match(&OF_GIT.replace_all(&TO_NOTHING.replace_all(&plain, ""), "")) || has_item(&code) || OPERATORS.is_match(&plain) && !has(&["[", "[[", "test", "find", "expr"]) {
        return Power::Surely;
    }
    let n = l.text.len();
    for i in 0..n {
        // @' and a line break: a here-string.
        if l.text[i] == '@' && l.zones[i] == Zone::Code && matches!(l.at(i + 1), Some('\'' | '"')) && matches!(l.at(i + 2), Some('\n' | '\r')) {
            return Power::Surely;
        }
    }
    // "$env:TEMP\x" and "a`nb" mean something only to PowerShell, unless
    // another program is handed that text.
    for s in l.strings.iter().filter(|s| !handed_over(s)) {
        let inside = l.slice(s).to_ascii_lowercase();
        let ticks: Vec<Option<char>> = inside.match_indices('`').map(|(i, _)| inside[i + 1..].chars().next()).collect();
        let escapes = !ticks.is_empty() && ticks.iter().all(|t| matches!(t, Some('n' | 't' | 'r' | '0' | '$')));
        if inside.contains("$env:") || escapes {
            return Power::Surely;
        }
    }
    let own_folder = all.iter().any(|p| text(&p.words[0]).starts_with(".\\") || text(&p.words[0]).starts_with("..\\"));
    let renamed = names.iter().any(|n| RENAMED.iter().any(|(w, _)| w == n));
    // Bash says `$?` for it, when the rest is Bash.
    let exit_code = plain.to_ascii_lowercase().contains("$lastexitcode") || l.strings.iter().filter(|s| !handed_over(s)).any(|s| l.slice(s).to_ascii_lowercase().contains("$lastexitcode"));
    // Bash has a `dir` as well; alone it is meant for its table.
    let listing = has(&["dir"]) && names.iter().all(|n| matches!(n.as_str(), "dir" | "findstr" | "sort" | "more"));
    if own_folder || renamed || exit_code || listing || all.iter().zip(&names).any(|(p, n)| n == "type" && shows_a_file(l, &code, p)) {
        return Power::Rather;
    }
    Power::No
}

/// Whether a string is text for a program of another language.
fn takes_code(code: &[char], all: &[Part], s: &Range<usize>) -> bool {
    owner(all, s.start).is_some_and(|p| TAKES_CODE.contains(&program(&code[p.words[0].clone()].iter().collect::<String>()).as_str()))
}

/// `$_` where PowerShell has one: in a block or behind a pipe. To Bash it is
/// the last word of the command before (`mkdir a && cd $_`).
fn has_item(code: &[char]) -> bool {
    let (mut blocks, mut piped) = (Vec::new(), false);
    for (i, c) in code.iter().enumerate() {
        let (before, next) = (i.checked_sub(1).map(|b| code[b]), code.get(i + 1).copied());
        match c {
            '{' => blocks.push(before != Some('$')),
            '}' => {
                blocks.pop();
            }
            '|' => piped = before != Some('|') && next != Some('|'),
            ';' | '\n' => piped = false,
            '&' if next == Some('&') => piped = false,
            '$' if next == Some('_') && !code.get(i + 2).is_some_and(|n| n.is_alphanumeric() || *n == '_') && (piped || blocks.contains(&true)) => return true,
            _ => {}
        }
    }
    false
}

/// The words of a command without its redirections, and the files these name.
fn redirected(code: &[char], words: &[Range<usize>]) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let (mut own, mut files) = (Vec::new(), Vec::new());
    let mut target = false;
    for w in words {
        if std::mem::take(&mut target) {
            files.push(w.clone());
            continue;
        }
        let Some(sign) = w.clone().find(|i| matches!(code[*i], '<' | '>')) else {
            own.push(w.clone());
            continue;
        };
        // `2>`, `&>`, `*>`: what stands in front of the sign belongs to it.
        if !code[w.start..sign].iter().all(|c| c.is_ascii_digit() || matches!(c, '&' | '*')) {
            own.push(w.start..sign);
        }
        match (sign..w.end).find(|i| !matches!(code[*i], '<' | '>' | '|' | '&' | '-')) {
            Some(name) => files.push(name..w.end),
            None => target = true,
        }
    }
    (own, files)
}

/// `type a.txt` shows a file to cmd.exe and PowerShell; to Bash `type node`
/// asks whether there is such a program. Nobody knows here what lies in the
/// folder, so it has to show in the name.
fn shows_a_file(l: &Lexed, code: &[char], p: &Part) -> bool {
    let (own, files) = redirected(code, &p.words[1..]);
    let plain = |w: &Range<usize>| l.slice(w).replace(['"', '\''], "");
    // `type npm.cmd >/dev/null 2>&1`: nobody wants to see it.
    let unseen = files.iter().any(|w| matches!(plain(w).to_ascii_lowercase().as_str(), "/dev/null" | "nul" | "$null"));
    // (The one that shows files has no options, Bash's own has.)
    !own.iter().any(|w| code[w.start] == '-') && own.iter().any(|w| names_file(&plain(w), unseen))
}

/// A path as only Windows has it, a name with an ending no program has, or one
/// in a folder. `unseen`: a script may be asked for as a program.
fn names_file(name: &str, unseen: bool) -> bool {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let ending = last.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    match ending.as_str() {
        "exe" | "com" => false,
        "cmd" | "bat" | "ps1" => !unseen,
        // `src/Makefile`, but `./gradlew` is a program.
        "" if !unseen && name.contains('/') && !["/", "~", "./", "../"].iter().any(|b| name.starts_with(b)) => true,
        // (`python3.11`)
        e if e.chars().all(|c| c.is_ascii_digit()) => name.contains('\\') || name.as_bytes().get(1) == Some(&b':'),
        _ => true,
    }
}

/// The same for a line whose quotes do not add up in Bash: a search for
/// PowerShell's words anywhere in it.
fn powershell_words(cmd: &str) -> bool {
    let low = cmd.to_lowercase();
    const MARKS: &[&str] = &["$env:", "$_.", "$_ ", "$psscriptroot", "$null", "$true", "$false", "[console]", "[system.", "[io.", "[math]", "[datetime]", "@'\n", "@\"\n", "-erroraction", "-literalpath", "`n", "`\"", " -like ", " -match "];
    MARKS.iter().any(|m| low.contains(m)) || cmd.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).any(is_cmdlet)
}

/// Syntax only a POSIX shell has.
fn surely_posix(l: &Lexed) -> bool {
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| pattern(r";\s*(?:then|fi|done|esac)\b|;\s*do\s+[^{\s]|\n\s*(?:then|fi|done|esac)\s*(?:$|[;\n|&>])|(?m:(?:^|[;&]\s*)export\s+[A-Za-z_]\w*=)|<<<|<<-?\s*(?:[A-Z][A-Z_]*|\x01+)\s*(?:$|[>|\n])"));
    if l.zones.iter().any(|z| matches!(z, Zone::Heredoc | Zone::Join)) {
        return true;
    }
    let code = l.code(false);
    let first = |p: &Part| code[p.words[0].clone()].iter().collect::<String>();
    SIGNS.is_match(&code.iter().collect::<String>()) || parts(&code).iter().any(|p| matches!(first(p).as_str(), "[" | "[["))
}

/// Things of a POSIX shell that PowerShell 5.1 does not understand, so a
/// command with them is Bash's unless it is clearly PowerShell.
fn posix_signs(l: &Lexed) -> bool {
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| pattern(r"/dev/null|&>|\s-(?:rf|fr)\s"));
    const TOOLS: &[&str] = &["head", "tail", "grep", "sed", "awk", "xargs", "wc", "cut", "tr", "uniq", "jq", "touch", "chmod", "which", "source", "export", "ln", "tar", "unzip", "du", "df"];
    let code = l.code(false);
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    // `ls -la`, `mkdir -p a`: PowerShell's own have no such options.
    let options = |p: &Part| p.words[1..].iter().any(|w| code[w.start] == '-' && w.len() < 5 && w.len() > 1);
    SIGNS.is_match(&code.iter().collect::<String>())
        || parts(&code).iter().any(|p| {
            let name = program(&text(&p.words[0]));
            TOOLS.contains(&name.as_str()) || matches!(name.as_str(), "ls" | "rm" | "cp" | "mv" | "mkdir" | "cat") && options(p) || finds_text(&code, p)
        })
}

/// cmd.exe's own syntax.
fn cmd_signs(l: &Lexed) -> bool {
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?m:^|&)[ \t]*@?(?:set\s+(?:/[ap]\s+)?(?:\x01|\w+=)|type\s+nul\b|mklink\s|echo\s+off\b|setlocal\b)|\bif\s+(?:/i\s+)?(?:not\s+)?(?:exist|defined|errorlevel)\s|\bfor\s+(?:/[a-z]\s+(?:\S+\s+)?)?%{1,2}[a-z]\s+in\s|%~"));
    // (`%cd%n` is a date in a format of git.)
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| pattern(r"%(?:(?i:userprofile|appdata|localappdata|username|programfiles|systemroot|errorlevel|comspec)|TEMP|TMP|CD|PATH)%"));
    const OWN: &[&str] = &["dir", "del", "erase", "rd", "rmdir", "copy", "move", "type", "ren", "md", "date"];
    let code = l.code(false);
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    let all = parts(&code);
    let plain: String = code.iter().collect();
    SIGNS.is_match(&plain)
        || VARIABLE.is_match(&plain)
        || l.strings.iter().any(|s| VARIABLE.is_match(&l.slice(s)) && !takes_code(&code, &all, s))
        || all.iter().any(|p| OWN.contains(&text(&p.words[0]).to_ascii_lowercase().as_str()) && p.words[1..].iter().any(|w| SWITCH.is_match(&text(w))))
}

/// A chain is at the top level of the command, or somewhere inside.
fn has_chain(cmd: &str) -> bool {
    let mut quote = None;
    let c: Vec<char> = cmd.chars().collect();
    for i in 0..c.len() {
        match (quote, c[i]) {
            (Some(q), x) if x == q => quote = None,
            (None, q @ ('"' | '\'')) => quote = Some(q),
            (None, x @ ('&' | '|')) if c.get(i + 1) == Some(&x) => return true,
            _ => {}
        }
    }
    false
}

// --------------------------------------------------------- the command as run

/// Replaces parts of a text, given in any order; none may overlap.
pub(super) fn edited(text: &[char], mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = String::with_capacity(text.len() + 16);
    let mut at = 0;
    for (r, new) in edits {
        if r.start < at {
            continue;
        }
        out.extend(&text[at..r.start]);
        out.push_str(&new);
        at = r.end;
    }
    out.extend(&text[at..]);
    out
}

/// A command of Bash without the line breaks it does not see: those behind a
/// backslash, but for the ones in quoted text, comments and here-documents.
pub(crate) fn joined(cmd: &str) -> Cow<'_, str> {
    // (Git Bash gets its scripts with these line breaks.)
    let cmd = if cmd.contains("\r\n") { Cow::Owned(cmd.replace("\r\n", "\n")) } else { Cow::Borrowed(cmd) };
    if !cmd.contains("\\\n") {
        return cmd;
    }
    let l = Lexed::new(&cmd);
    let edits: Vec<(Range<usize>, String)> = l.joins.iter().filter(|j| **j < l.sure).map(|j| (*j..j + 2, String::new())).collect();
    if edits.is_empty() { cmd } else { Cow::Owned(edited(&l.text, edits)) }
}

/// The command `cmd` turns into for its shell: what `command_risk` reads and
/// [`pick`] hands over. Doing it twice changes nothing.
pub fn as_run(cmd: &str, dialect: Dialect) -> Cow<'_, str> {
    match dialect {
        // cmd.exe knows no `;` between commands: `del /q a; echo x` would
        // delete "echo" and "x" as well.
        Dialect::Cmd => {
            let l = Lexed::of_any_shell(cmd);
            let code = l.code(true);
            let ends = |i: usize| code[i] == ';' && code.get(i + 1).is_some_and(|n| n.is_whitespace());
            if !(0..code.len()).any(ends) || code.contains(&'(') {
                return Cow::Borrowed(cmd);
            }
            Cow::Owned(edited(&l.text, (0..code.len()).filter(|i| ends(*i)).map(|i| (i..i + 1, " &".into())).collect()))
        }
        Dialect::PowerShell => {
            static MARKS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)nul|/[a-z]/"));
            let text = unwrapped(cmd).map_or(Cow::Borrowed(cmd), |w| Cow::Owned(w.script));
            if !MARKS.is_match(&text) {
                return text;
            }
            let chars: Vec<char> = text.chars().collect();
            // (Broken quoting is left for PowerShell to complain about.)
            let Some(code) = powershell_code(&chars) else { return text };
            // `> nul` is an error in 5.1.
            let mut edits = to_nothing(&code, "$null");
            edits.extend(on_drives(&chars, &code));
            if edits.is_empty() { text } else { Cow::Owned(edited(&chars, edits)) }
        }
        Dialect::Posix => {
            // Something in it may be written for Windows.
            static MARKS: LazyLock<Regex> = LazyLock::new(|| {
                let names: Vec<&str> = NATIVE.iter().copied().chain(RENAMED.iter().map(|(w, _)| *w)).chain(["powershell", "pwsh", "type", "find", "activate"]).collect();
                pattern(&format!(r"(?i)\\|nul|/d|lastexitcode|\b(?:{})\b", names.join("|").replace('.', r"\.")))
            });
            let cmd = joined(cmd);
            if !MARKS.is_match(&cmd) {
                return cmd;
            }
            let l = Lexed::new(&cmd);
            let edits = windows_habits(&l);
            if edits.is_empty() { cmd } else { Cow::Owned(edited(&l.text, edits)) }
        }
    }
}

/// Where output is sent to `nul` or `$null`, in the words of the shell. (To
/// Bash `nul` is a file, one that Windows can hardly delete again.)
fn to_nothing(code: &[char], name: &str) -> Vec<(Range<usize>, String)> {
    static NOTHING: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)>[ \t]*(nul|\$null)(?:[\s|&;)}]|$)"));
    let plain: String = code.iter().collect();
    let groups = NOTHING.captures_iter(&plain).filter_map(|c| c.get(1)).filter(|g| g.as_str() != name);
    groups.map(|g| (plain[..g.start()].chars().count(), g.as_str().chars().count())).map(|(from, n)| (from..from + n, name.to_string())).collect()
}

/// PowerShell's text with everything hidden that is no command text there:
/// strings, here-strings, escaped characters, `${names}`; comments are blank.
/// `None` when a quote is not closed.
fn powershell_code(text: &[char]) -> Option<Vec<char>> {
    let at = |i: usize| text.get(i).copied().unwrap_or(' ');
    // (It takes the quotes of a word processor as well.)
    let single = |i: usize| "'‘’‚‛".contains(at(i));
    let double = |i: usize| "\"“”„".contains(at(i));
    let mut code = text.to_vec();
    // Open strings (`None`) and `$( )` in them, with the depth of their parentheses.
    let mut open: Vec<Option<usize>> = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let c = at(i);
        // Up to where something else than command text goes, and what stands for it.
        let (end, sign) = if let Some(None) = open.last() {
            if c == '`' || double(i) && double(i + 1) {
                (i + 2, HIDDEN)
            } else {
                if double(i) {
                    open.pop();
                } else if c == '$' && at(i + 1) == '(' {
                    open.push(Some(0));
                }
                (i + 1, HIDDEN)
            }
        } else if c == '@' && (single(i + 1) || double(i + 1)) && text[i + 2..].iter().find(|c| !matches!(c, ' ' | '\t' | '\r')) == Some(&'\n') {
            // A here-string: up to its mark at the start of a line.
            let ends = |k: &usize| at(*k) == '\n' && at(*k + 2) == '@' && if single(i + 1) { single(*k + 1) } else { double(*k + 1) };
            ((i + 2..text.len()).find(ends)? + 3, HIDDEN)
        } else if single(i) {
            let mut end = i + 1;
            while !single(end) || single(end + 1) {
                if end >= text.len() {
                    return None;
                }
                end += if single(end) { 2 } else { 1 };
            }
            (end + 1, HIDDEN)
        } else if double(i) {
            open.push(None);
            (i + 1, HIDDEN)
        } else if c == '`' {
            // Before a line break it joins the lines.
            match (at(i + 1), at(i + 2)) {
                ('\r', '\n') => (i + 3, ' '),
                ('\n', _) => (i + 2, ' '),
                _ => (i + 2, HIDDEN),
            }
        } else if c == '{' && i > 0 && at(i - 1) == '$' {
            ((i..text.len()).find(|k| at(*k) == '}')? + 1, HIDDEN)
        } else if c == '#' && (i == 0 || at(i - 1).is_whitespace() || "(){};,|&".contains(at(i - 1))) {
            ((i..text.len()).find(|k| at(*k) == '\n').unwrap_or(text.len()), ' ')
        } else if c == '<' && at(i + 1) == '#' {
            ((i + 2..text.len()).find(|k| at(*k) == '#' && at(*k + 1) == '>')? + 2, ' ')
        } else {
            if let Some(Some(depth)) = open.last_mut() {
                match c {
                    '(' => *depth += 1,
                    ')' => *depth -= 1,
                    _ => {}
                }
                if c == ')' && *depth == 0 {
                    open.pop();
                }
            }
            i += 1;
            continue;
        };
        let end = end.min(text.len());
        code[i..end].fill(sign);
        i = end;
    }
    open.is_empty().then_some(code)
}

/// A command for Windows PowerShell with an encoding of its own, one without a
/// BOM, wherever it names `[Text.Encoding]::UTF8`: what .NET gives there can
/// have one (see `POWERSHELL_51_FILES` in `exec_sessions`).
pub(crate) fn without_mark(cmd: &str) -> Cow<'_, str> {
    static UTF8: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)\[(?:system\.)?text\.encoding\]::utf8\b"));
    let text: Vec<char> = cmd.chars().collect();
    let Some(code) = powershell_code(&text) else { return Cow::Borrowed(cmd) };
    let code: String = code.iter().collect();
    let place = |m: regex::Match| {
        let from = code[..m.start()].chars().count();
        from..from + m.as_str().chars().count()
    };
    Cow::Owned(edited(&text, UTF8.find_iter(&code).map(|m| (place(m), "([Text.UTF8Encoding]::new($false))".to_string())).collect()))
}

/// The last character in front of `at` that is no blank.
fn in_front(code: &[char], at: usize) -> Option<char> {
    code[..at].iter().rfind(|c| !c.is_whitespace()).copied()
}

/// What is wanted where a value of PowerShell stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// Nobody can tell: it is a path when there is such a folder.
    Any,
    Path,
    Text,
}

/// The method whose arguments begin with the bracket at `at`:
/// `[IO.File]::Copy('a', 'b')`.
fn method(code: &[char], at: usize) -> Option<String> {
    let dot = code[..at].iter().rposition(|c| !c.is_alphanumeric())?;
    Some(code[dot + 1..at].iter().collect::<String>().to_ascii_lowercase()).filter(|m| code[at] == '(' && !m.is_empty() && matches!(code[dot], '.' | ':'))
}

/// Whether what begins with this word is a value and no command: a value begins
/// with a quote, a bracket, a `$` or a number; `(ls).Count -gt 1`.
fn is_value(code: &[char], head: &Range<usize>) -> bool {
    let first = code[head.start];
    !"./\\~_%?".contains(first) && !(first.is_alphanumeric() && code[head.clone()].iter().any(|c| c.is_alphabetic()))
}

/// What a command of PowerShell, a method or a value has in it that may be a
/// path, and whether it can be nothing else. What is shown, compared, put in the
/// place of something or written into a file is text. `own`: its words, `to`:
/// the command its output goes to, `wanted`: what a value is to be.
fn told_paths(code: &[char], own: &[Range<usize>], to: &str, wanted: Wanted) -> Vec<(Range<usize>, bool)> {
    /// They are given text, or names of properties; so are methods of a text.
    const TEXT: &[&str] = &[
        "echo", "write", "write-output", "write-host", "write-error", "write-warning", "write-verbose", "write-debug", "write-information", "throw", "read-host", "where-object", "where", "?", "foreach-object", "foreach", "%", "select-object", "select", "sort-object", "sort",
        "group-object", "group", "measure-object", "measure", "set-variable", "sv", "new-variable", "nv", "set-clipboard", "scb", "replace", "split", "contains", "startswith", "endswith", "indexof", "writeline", "append", "appendline",
    ];
    /// One word is the path, what else they are given is text.
    const ONE: &[&str] = &[
        "set-content", "sc", "add-content", "ac", "out-file", "new-item", "ni", "set-item", "si", "set-itemproperty", "sp", "new-itemproperty", "join-path", "writealltext", "writealllines", "writeallbytes", "appendalltext", "appendalllines", "createdirectory",
    ];
    /// What they look for comes first.
    const SEEK: &[&str] = &["select-string", "sls", "findstr", "grep", "egrep", "rg"];
    /// `Set-Location`, `Expand-Archive`: nobody tells them anything but paths.
    const PLACES: &[&str] = &["item", "childitem", "content", "location", "path", "archive", "csv", "clixml", "file", "filehash", "acl", "webrequest"];
    const PATHS: &[&str] = &["path", "literalpath", "pspath", "filepath", "target", "destination", "destinationpath", "outfile", "workingdirectory"];
    const TEXTS: &[&str] = &["value", "inputobject", "pattern", "message", "body", "property", "description", "title", "text", "replace", "match", "like", "split", "join"];
    const SWITCHES: &[&str] = &["force", "append", "nonewline", "noclobber", "passthru", "confirm", "whatif", "asbytestream", "simplematch", "casesensitive", "allmatches", "notmatch", "quiet", "list", "raw"];
    static COMPARED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?:^|\x01)-[ic]?(?:replace|split|join|(?:not)?(?:match|like|contains|in)|eq|ne|f)$"));
    // What makes a text of a value and leaves its beginning: `'/d/{0}' -f $x`.
    static FORMED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^-[ic]?(?:f|join|replace)$"));
    // (`-Val` is short for `-Value`.)
    let is = |p: &str, list: &[&str]| p.len() > 1 && list.iter().any(|l| l.starts_with(p));
    let word = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    let (own, files) = redirected(code, own);
    let mut out: Vec<(Range<usize>, bool)> = files.iter().map(|f| (f.clone(), true)).collect();
    let Some(head) = own.first() else { return out };
    let known = wanted == Wanted::Path;
    let all = own.iter().map(|w| (w.clone(), known));
    let (first, written) = (code[head.start], word(head));
    let sign = code[..head.start].iter().rposition(|c| !c.is_whitespace());
    if let Some(m) = sign.and_then(|b| method(code, b)) {
        if ONE.contains(&m.as_str()) {
            let end = head.clone().find(|i| code[*i] == ',').unwrap_or(head.end);
            out.push((head.start..end, true));
        } else if !TEXT.contains(&m.as_str()) {
            out.extend(all);
        }
        return out;
    }
    // `& 'C:\a.exe'`, but not `a && 'b'`.
    let called = sign.is_some_and(|b| code[b] == '&' && (b == 0 || code[b - 1] != '&'));
    if !called && is_value(code, head) {
        if wanted == Wanted::Text || !files.is_empty() || ONE.contains(&to) {
            return out;
        }
        if known && own.get(1).is_some_and(|w| FORMED.is_match(&word(w))) {
            out.push((head.clone(), true));
        } else if !own.iter().any(|w| COMPARED.is_match(&word(w))) {
            out.extend(all);
        }
        return out;
    }
    // `@{ Path = '/c/x'; Name = 'y' }`: only the name tells what it is.
    if !called && (written.contains('=') || own.get(1).is_some_and(|w| word(w) == "=")) {
        let name = written.split('=').next().unwrap_or_default().to_ascii_lowercase();
        if PATHS.contains(&name.as_str()) {
            out.extend(all);
        }
        return out;
    }
    if called || first == '/' {
        out.push((head.clone(), false));
    }
    let (name, args) = (program(&written), &own[1..]);
    if TEXT.contains(&name.as_str()) {
        return out;
    }
    let (one, seeks) = (ONE.contains(&name.as_str()), SEEK.contains(&name.as_str()));
    let alias = [SHARED, WINDOWS_ONLY].iter().any(|l| l.contains(&name.as_str())) || RENAMED.iter().any(|(w, _)| *w == name);
    let cmdlet = one || alias || is_cmdlet(&written);
    // (`curl.exe` is a program.)
    let places = !written.contains('.') && (one || alias || name.split_once('-').is_some_and(|(_, n)| PLACES.contains(&n)));
    let sure = places || matches!(name.as_str(), "robocopy" | "xcopy" | "tee-object");
    let small = |w: &Range<usize>| word(w).to_ascii_lowercase();
    let names = |list: &[&str]| cmdlet && args.iter().any(|w| small(w).strip_prefix('-').is_some_and(|p| is(p, list)));
    // Of the words without a name in front: how many are none of a path.
    let skip = usize::from(seeks && !names(&["pattern"]));
    let most = if one { usize::from(!names(PATHS)) } else { usize::MAX };
    let (mut place, mut param, mut path) = (0, None, false);
    for w in args {
        if let Some(p) = small(w).strip_prefix('-') {
            // `--out=/c/x`
            if p.contains('=') {
                out.push((w.clone(), false));
            }
            // (A program's own options say nothing about what follows.)
            param = Some(p.to_string()).filter(|p| if cmdlet { !is(p, SWITCHES) } else { TEXTS.contains(&p.as_str()) });
            continue;
        }
        // Behind a comma it is one more of the same.
        if in_front(code, w.start) != Some(',') {
            path = match param.take() {
                Some(p) if one => is(&p, PATHS),
                Some(p) => !is(&p, TEXTS),
                None => {
                    place += 1;
                    place > skip && place <= most
                }
            };
        }
        if path {
            out.push((w.clone(), sure));
        }
    }
    out
}

/// `/c/Users` is a folder "c" on the current drive to PowerShell. It becomes
/// `C:/Users` wherever a word or a string begins with it and is no text (see
/// [`told_paths`]): a line that is turned by half works in two places at once.
/// `/c/ao-nam` may be a page of a site, so such a folder has to be there, unless
/// a command that takes nothing but paths names it, itself or in a variable: it
/// may be about to make it. What stands in brackets is wanted as the word it
/// belongs to: behind `New-Item` a path, behind `-Value` a text.
fn on_drives(text: &[char], code: &[char]) -> Vec<(Range<usize>, String)> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^["']?(?:--?[\w-]+=)?(/([A-Za-z])/)((?:`.|[^/\\*?\[\]$`;"',])*)([*?\[\]$`])?"#));
    // `$x = …`, `[string]$x=…`, `$f in …`
    static SET: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^(?:\[[\w.,\[\]]+\][ \t]*)?\$\{?([\w:]+)\}?[ \t]*(\+?=|in[ \t])"));
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^"?\$\{?([\w:]+)"#));
    // `New-Item @p`: the table `$p` holds its parameters.
    static SPLAT: LazyLock<Regex> = LazyLock::new(|| pattern(r"^@(\w+)$"));
    /// What stands in the brackets behind these is nothing they are given.
    const KEYWORDS: &[&str] = &["if", "elseif", "while", "until", "for", "foreach", "switch", "catch", "param", "function", "filter", "return"];
    const EACH: &[&str] = &["foreach-object", "foreach", "%"];
    let begins = |r: Range<usize>| text[r].iter().take(300).collect::<String>();
    let there = |p: &str| Path::new(p).exists();
    let bracket = |c: &char| matches!(c, '(' | '{');
    let all = split(code, true);
    // The commands inside of the brackets of each, and those in none.
    let mut inside: Vec<Vec<usize>> = vec![Vec::new(); all.len()];
    let mut left: Vec<usize> = Vec::new();
    let mut holders: std::collections::BTreeMap<usize, Option<usize>> = Default::default();
    for (n, p) in all.iter().enumerate() {
        let holder = p.inner.and_then(|at| *holders.entry(at).or_insert_with(|| (0..n).rev().find(|m| all[*m].words.iter().any(|w| w.contains(&at)))));
        match holder {
            Some(m) => inside[m].push(n),
            None => left.push(n),
        }
    }
    let mut wanted = vec![(Wanted::Any, false); all.len()];
    // The variables, the tables of parameters and the folders that commands
    // which take nothing but paths name, and where they name a `$_`.
    let (mut vars, mut tables, mut named): (Vec<String>, Vec<String>, Vec<String>) = Default::default();
    let mut items: Vec<usize> = Vec::new();
    let mut found: Vec<(usize, String, String, bool)> = Vec::new();
    // (From the end: a variable has its value before a command is told it. But
    // each before what stands in its brackets.)
    while let Some(n) = left.pop() {
        left.extend(&inside[n]);
        let p = &all[n];
        let from = p.words[0].start;
        let said = begins(from..text.len());
        let set = SET.captures(&said);
        let from = from + set.as_ref().map_or(0, |c| c[0].chars().count());
        let var = set.as_ref().map(|c| c[1].to_lowercase());
        let listed = var.as_ref().is_some_and(|v| v.starts_with("env:"));
        let (mut want, in_line) = wanted[n];
        if let (Some(c), Some(v)) = (&set, &var) {
            // (`$x += '/c/x'` goes on with what is in it.)
            want = if &c[2] != "+=" && vars.contains(v) { Wanted::Path } else { Wanted::Any };
        }
        // Its words, and the same up to a bracket: what stands in that is read
        // by itself.
        let (mut held, mut own): (Vec<Range<usize>>, Vec<Range<usize>>) = Default::default();
        for w in p.words.iter().filter(|w| w.end > from) {
            let mut w = w.start.max(from)..w.end;
            let cut = code[w.clone()].iter().position(bracket).map_or(w.end, |i| w.start + i);
            // `Set-Location('/d/x')`: the bracket is a word of its own.
            if own.is_empty() && cut > w.start && cut < w.end && code[cut] == '(' && code[w.start].is_alphabetic() && !code[w.start..cut].iter().any(|c| matches!(c, '.' | ':' | '=')) {
                held.push(w.start..cut);
                own.push(w.start..cut);
                w.start = cut;
            }
            own.push(w.start..cut);
            held.push(w);
        }
        let name = |r: Range<usize>| program(&code[r].iter().take_while(|c| !bracket(*c)).collect::<String>());
        let runs = own.first().map(|w| name(w.clone())).unwrap_or_default();
        let next = all[n + 1..].iter().find(|q| q.inner == p.inner).filter(|q| q.piped);
        let to = next.map(|q| name(q.words[0].clone())).unwrap_or_default();
        // `Set-Content a.txt ('/c/x/b.txt' | % { Get-Content $_ })`: the text is
        // what comes out of the pipe, not what goes into it.
        if want == Wanted::Text && next.is_some() {
            want = Wanted::Any;
        }
        // `'/d/a', '/d/b' | % { mkdir $_ }`
        if let Some(q) = next.filter(|_| want == Wanted::Any && EACH.contains(&to.as_str())) {
            let around = |r: &Part, i: usize| r.words[0].start <= i && r.words.last().is_some_and(|w| i < w.end) && EACH.contains(&name(r.words[0].clone()).as_str());
            if items.iter().any(|i| all.iter().rfind(|r| around(*r, *i)).is_some_and(|r| r.words[0].start == q.words[0].start)) {
                want = Wanted::Path;
            }
        }
        // What it is handed in quotes is a command line, or a script.
        let line = TAKES_CODE.contains(&runs.as_str()) || matches!(runs.as_str(), "start-process" | "start" | "saps" | "invoke-expression" | "iex") || in_line && own.first().is_some_and(|w| is_value(code, w));
        let told = told_paths(code, &own, &to, want);
        for (w, sure) in &told {
            // (So does what stands behind a `+`: `$root + '/c/x'`.)
            let first = Some(w.start).filter(|at| in_front(code, *at) != Some('+'));
            // Each of a list by itself: `a, '/c/x'`, `"$env:PATH;/c/x"`, and
            // each word of such a line: `cmd /c "cd /c/x"`.
            let ends = |i: &usize| matches!(code[*i], '=' | ',' | ']') || listed && text[*i] == ';' || line && code[*i] == HIDDEN && matches!(text[*i], ' ' | ';' | '"' | '\'');
            for at in first.into_iter().chain(w.clone().filter(ends).map(|i| i + 1)) {
                let piece = begins(at..w.end);
                if let Some(v) = VARIABLE.captures(&piece).filter(|_| *sure) {
                    if &v[1] == "_" {
                        items.push(at);
                    }
                    vars.push(v[1].to_lowercase());
                }
                if let Some(t) = SPLAT.captures(&piece).filter(|_| *sure) {
                    tables.push(t[1].to_lowercase());
                }
                let Some(c) = PATH.captures(&piece) else { continue };
                let drive = format!("{}:/", c[2].to_ascii_uppercase());
                let folder = format!("{drive}{}", c[3].replace('`', "")).to_lowercase();
                // (Nobody can look for `/d/moi_$x`.)
                let counts = if *sure { there(&drive) } else { !c[3].is_empty() && c.get(4).is_none() && there(&folder) };
                if *sure && counts {
                    named.push(folder.clone());
                }
                found.push((at + piece[..c.get(1).map_or(0, |m| m.start())].chars().count(), drive, folder, counts));
            }
        }
        for &k in &inside[n] {
            let Some(at) = all[k].inner else { continue };
            let Some(i) = held.iter().position(|w| w.contains(&at)) else { continue };
            let start = held[i].start;
            // `@( … )`, `$( … )`
            let mut from = at;
            while from > start && matches!(code[from - 1], '@' | '$') {
                from -= 1;
            }
            wanted[k] = if code[at] == '{' {
                let path = if from < at { var.as_ref().is_some_and(|v| tables.contains(v)) } else { var.is_some() && want == Wanted::Path && matches!(runs.as_str(), "if" | "switch") };
                (if path { Wanted::Path } else { Wanted::Any }, false)
            } else if method(code, at).is_some() || KEYWORDS.contains(&runs.as_str()) || from > start && !matches!(code[from - 1], ',' | ']' | '=') {
                continue;
            } else if in_front(code, from) == Some('+') {
                (Wanted::Text, false)
            } else {
                match told.iter().find(|(w, _)| w.start == own[i].start) {
                    None => (Wanted::Text, false),
                    Some((_, sure)) => (if *sure { Wanted::Path } else { Wanted::Any }, line),
                }
            };
        }
    }
    found.retain(|(_, _, folder, counts)| *counts || named.contains(folder));
    found.into_iter().map(|(at, drive, ..)| (at..at + 3, drive)).collect()
}

/// What people used to Windows write and Bash would misread: `C:\a\b`,
/// `cd /d`, `> nul`, `2>$null`, `.venv\Scripts\activate`, `| find "x"`, the
/// words of `xcopy`, and `$_` in a script for PowerShell.
fn windows_habits(l: &Lexed) -> Vec<(Range<usize>, String)> {
    let mut out: Vec<(Range<usize>, String)> = l.folders.iter().map(|f| (f.clone(), l.slice(f).replace('\\', "/"))).collect();
    let nested = l.code(false);
    out.extend(to_nothing(&nested, "/dev/null"));
    out.extend(exit_code(l));
    for p in parts(&nested) {
        let text = |r: &Range<usize>| nested[r.clone()].iter().collect::<String>();
        let name = program(&text(&p.words[0]));
        let head = &p.words[0];
        if let Some(edits) = activation(l, &nested, &p) {
            out.extend(edits);
        } else if finds_text(&nested, &p) {
            out.extend(find_as_grep(l, &nested, &p));
            continue;
        } else if let Some(edits) = Some(&p).filter(|_| name == "findstr").and_then(|p| findstr_as_grep(l, p)) {
            out.extend(edits);
            continue;
        } else if NATIVE.contains(&name.as_str()) {
            native_words(l, &nested, &p, &name, &mut out);
            // `fc a b`: Bash has an fc of its own, which says nothing at all.
            if name == "fc" && head.len() == 2 && p.words.len() > 2 {
                out.push((head.clone(), "fc.exe".into()));
            }
            continue;
        }
        // (Without a file it is a word of the script: `case $1 in … copy) …`.)
        if let Some((_, own)) = RENAMED.iter().find(|(w, _)| *w == name && head.len() == w.len() && p.words.len() > 1 && !is_made(&nested, w)) {
            out.push((head.clone(), own.to_string()));
        } else if name == "type" && shows_a_file(l, &nested, &p) {
            out.push((head.clone(), "cat".into()));
        }
        // `mkdir a\b\c` makes the folders above it, too, where it comes from.
        if matches!(name.as_str(), "mkdir" | "md") && p.words[1..].iter().any(|w| l.slice(w).contains('\\')) && !p.words[1..].iter().any(|w| nested[w.start] == '-') {
            out.push((p.words[1].start..p.words[1].start, "-p ".into()));
        }
        if matches!(name.as_str(), "cd" | "pushd") && p.words.len() > 2 && text(&p.words[1]).eq_ignore_ascii_case("/d") {
            out.push((p.words[1].start..p.words[2].start, String::new()));
        }
        // The first word behind `grep` is a pattern, `echo` and `tr` have no paths.
        let from = match name.as_str() {
            "grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "gawk" | "perl" => p.words.iter().skip(1).position(|w| nested[w.start] != '-').map_or(p.words.len(), |n| n + 2),
            "echo" | "printf" | "tr" | "expr" => p.words.len(),
            _ => 0,
        };
        for (i, w) in p.words.iter().enumerate() {
            slashes(l, w, &name, i >= from, &mut out);
        }
    }
    let code = l.code(true);
    for p in parts(&code) {
        let name = program(&code[p.words[0].clone()].iter().collect::<String>());
        if matches!(name.as_str(), "powershell" | "pwsh") {
            keep_variables(l, &code, &p, &mut out);
        }
    }
    out.retain(|(r, _)| r.end <= l.sure);
    out
}

/// Whether a script gives a name of its own to something: `copy() { …`,
/// `alias copy='cp -i'`.
fn is_made(code: &[char], name: &str) -> bool {
    let code: String = code.iter().collect();
    pattern(&format!(r"(?m)(?:^|[\s;&|{{(])(?:{name}[ \t]*\([ \t]*\)|(?:function|alias)[ \t]+{name}\b)")).is_match(&code)
}

/// `$LASTEXITCODE` is empty in Bash, which has `$?`.
fn exit_code(l: &Lexed) -> Vec<(Range<usize>, String)> {
    static CODE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)\$(?:lastexitcode\b|\{lastexitcode\})"));
    let all: String = l.text.iter().collect();
    let mut found = CODE.find_iter(&all).map(|m| (all[..m.start()].chars().count(), m.as_str().chars().count())).peekable();
    if found.peek().is_none() {
        return Vec::new();
    }
    let outside = l.code(true);
    let owners = parts(&outside);
    let own = |at: usize| match l.zones[at] {
        Zone::Code => true,
        Zone::Quoted => l.strings.iter().any(|s| s.contains(&at) && !takes_code(&outside, &owners, s)) && l.text[at - 1] != '\\',
        _ => false,
    };
    found.filter(|(at, _)| own(*at)).map(|(at, n)| (at..at + n, "$?".to_string())).collect()
}

/// `.venv\Scripts\activate`, also as `.bat` or behind `call`: run as a program
/// it changes nothing for the commands behind it, and those would use another
/// Python. The script for Bash lies beside it.
fn activation(l: &Lexed, code: &[char], p: &Part) -> Option<Vec<(Range<usize>, String)>> {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^((?:.*/)?scripts/activate)(\.bat|\.ps1)?$"));
    let head = l.slice(&p.words[0]).to_ascii_lowercase();
    let behind = matches!(head.as_str(), "call" | "source" | ".") && p.words.len() > 1;
    let script = &p.words[usize::from(behind)];
    let written = l.slice(script);
    let path = written.replace(['"', '\''], "").replace(r"\\", r"\").replace(r"\ ", " ").replace('\\', "/");
    let found = SCRIPT.captures(&path)?;
    if behind && head != "call" && found.get(2).is_none() {
        return None;
    }
    let quote = if written.contains(['"', '\'', ' ']) { "\"" } else { "" };
    let mut out = vec![(p.words[0].start..script.end, format!("source {quote}{}{quote}", &found[1]))];
    // cmd.exe goes on behind a `&`; Bash would do this one aside.
    let end = p.words.last().map_or(script.end, |w| w.end);
    let next = (end..code.len()).find(|i| !matches!(code[*i], ' ' | '\t'));
    if let Some(i) = next.filter(|i| code[*i] == '&' && code.get(i + 1) != Some(&'&') && code[i + 1..].iter().any(|c| !c.is_whitespace())) {
        out.push((i..i + 1, ";".into()));
    }
    Some(out)
}

/// A switch of Windows' `find`.
fn find_switch(word: &str) -> Option<&'static str> {
    Some(match word.to_ascii_lowercase().as_str() {
        "/c" => "-c",
        "/i" => "-i",
        "/n" => "-n",
        "/v" => "-v",
        "/off" | "/offline" => "",
        _ => return None,
    })
}

/// `tasklist | find "x"`, `find /c /v "" a.txt`: Windows' `find`, which looks
/// for a text. Bash's own looks for files, never reads its input, and begins
/// `find /c` with all of the drive C.
fn finds_text(code: &[char], p: &Part) -> bool {
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    if !matches!(text(&p.words[0]).to_ascii_lowercase().as_str(), "find" | "find.exe") {
        return false;
    }
    let args: Vec<String> = p.words[1..].iter().map(text).collect();
    // (It wants the text in quotes: `echo a | find src` is Bash's own.)
    let quoted = args.iter().find(|a| find_switch(a).is_none()).is_some_and(|a| a.starts_with(HIDDEN));
    quoted && !args.iter().any(|a| a.starts_with(['-', '!', '\\'])) && (p.piped || args.iter().any(|a| find_switch(a).is_some()))
}

/// The same search with `grep -F`.
fn find_as_grep(l: &Lexed, code: &[char], p: &Part) -> Vec<(Range<usize>, String)> {
    let switch = |w: &Range<usize>| find_switch(&code[w.clone()].iter().collect::<String>());
    let mut out = vec![(p.words[0].clone(), "grep -F".to_string())];
    let wanted = p.words[1..].iter().find(|w| switch(w).is_none());
    // Nothing contains the empty text: `find /v ""` shows every line.
    let empty = wanted.is_some_and(|w| matches!(l.slice(w).as_str(), "\"\"" | "''"));
    let mut without = false;
    for w in &p.words[1..] {
        let Some(own) = switch(w) else { continue };
        without |= own == "-v";
        out.push((w.clone(), if empty && own == "-v" { String::new() } else { own.to_string() }));
    }
    if let Some(w) = wanted {
        if empty && !without {
            out.push((w.start..w.start, "-v ".into()));
        } else if l.slice(w).trim_start_matches(['"', '\'']).starts_with('-') {
            out.push((w.start..w.start, "-e ".into()));
        }
    }
    out
}

/// `findstr /n "Áo" a.csv`: findstr reads files in the code page of DOS and
/// finds no letter with an accent, but says that nothing matched. The same with
/// `grep -F`; `None` when it asks for something that does not do.
fn findstr_as_grep(l: &Lexed, p: &Part) -> Option<Vec<(Range<usize>, String)>> {
    let mut out = vec![(p.words[0].clone(), "grep -F".to_string())];
    let mut sought = false;
    let mut accents = false;
    for w in &p.words[1..] {
        let t = l.slice(w);
        let phrase = t.get(..3).filter(|s| s.eq_ignore_ascii_case("/c:")).map(|_| t[3..].to_string());
        let bare = phrase.as_deref().unwrap_or(&t).trim_matches(['"', '\'']).to_string();
        if phrase.is_none() && t.starts_with('/') {
            let own = match t.to_ascii_lowercase().as_str() {
                "/i" => "-i",
                "/n" => "-n",
                "/v" => "-v",
                "/x" => "-x",
                "/m" => "-l",
                "/l" => "",
                _ => return None,
            };
            out.push((w.clone(), own.into()));
        } else if phrase.is_some() || !sought {
            // (These would mean more to findstr, or to Bash.)
            if bare.is_empty() || bare.contains(['"', '\'', '$', '`', '\\']) || phrase.is_none() && bare.contains(['.', '*', '^', '[', ']']) {
                return None;
            }
            accents |= !bare.is_ascii();
            // Several words are looked for one by one, a phrase as it is.
            let words: Vec<&str> = if phrase.is_some() { vec![&bare] } else { bare.split_whitespace().collect() };
            out.push((w.clone(), words.iter().map(|x| format!("-e '{x}'")).collect::<Vec<_>>().join(" ")));
            sought = true;
        } else {
            slashes(l, w, "", true, &mut out);
        }
    }
    (sought && accents).then_some(out)
}

/// Programs of Windows that take `/x` for a switch and want their paths with
/// backslashes.
const NATIVE: &[&str] = &[
    "cmd", "taskkill", "tasklist", "findstr", "xcopy", "robocopy", "reg", "sc", "schtasks", "net", "netsh", "icacls", "attrib", "where", "ipconfig", "msbuild", "cl", "link", "shutdown", "wmic", "tree", "tree.com", "more", "more.com", "explorer", "fc", "takeown", "cipher", "systeminfo",
    "driverquery", "wevtutil", "msiexec", "regsvr32", "csc", "dumpbin", "signtool", "iscc", "nmake", "chkdsk",
];
/// Commands that take files and nothing else, so `src\*` is a folder's content.
/// (Not `rm`: `foo\*` may well be a file with a star in its name.)
const FILES: &[&str] = &["cd", "pushd", "ls", "cp", "mv", "cat", "mkdir", "rmdir", "touch", "head", "tail", "stat", "du", "copy", "move", "ren", "md", "rd", "type"];

/// Those of them that take a `/` in the middle of a path for a switch
/// (`findstr x src/a.js` opens `a.js`).
const BACKSLASHES: &[&str] = &["findstr", "xcopy", "robocopy", "fc", "more", "more.com", "tree", "tree.com", "attrib", "icacls", "takeown"];

/// The words of a program of Windows, which reads them its own way: every
/// backslash is one, that of `dest\ /E` ends the folder's name, and `*.js` is
/// for the program (`findstr /s` looks in every folder for it). Bash gets them
/// so that it leaves them alone.
fn native_words(l: &Lexed, code: &[char], p: &Part, name: &str, out: &mut Vec<(Range<usize>, String)>) {
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*(?:/|[A-Za-z]:|\.{1,2}\\|%|$)"));
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    let args = &p.words[1..];
    slashes(l, &p.words[0], "", true, out);
    let is_switch = |w: &Range<usize>| l.text[w.start] == '/';
    // `xcopy src\ dest\`: one word to Bash, but two are needed.
    let two = matches!(name, "xcopy" | "robocopy") && args.iter().filter(|w| !is_switch(w)).count() < 2;
    // The text findstr looks for is no path.
    let given = args.iter().any(|w| matches!(text(w).get(..3).map(str::to_ascii_lowercase).as_deref(), Some("/c:" | "/g:")));
    let sought = if name == "findstr" && !given { args.iter().position(|w| !is_switch(w)) } else { None };
    let mut redirected = false;
    for (n, w) in args.iter().enumerate() {
        // `> out\x.txt` is opened by Bash.
        let operator = text(w).trim_start_matches(|c: char| c.is_ascii_digit() || c == '&').starts_with(['>', '<']);
        if std::mem::replace(&mut redirected, operator && text(w).ends_with(['>', '<'])) || operator {
            slashes(l, w, "", true, out);
            continue;
        }
        let turn = |t: &str| BACKSLASHES.contains(&name) && sought != Some(n) && !t.starts_with('/') && t.contains('/') && !t.contains("://");
        let raw = l.slice(w);
        if let Some(q) = ['"', '\''].into_iter().find(|q| raw.len() > 1 && raw.starts_with(*q) && raw.ends_with(*q) && raw.matches(*q).count() == 2) {
            if turn(&raw[1..raw.len() - 1]) {
                out.push((w.clone(), raw.replace('/', if q == '"' { r"\\" } else { r"\" })));
            }
            continue;
        }
        let bare = |i: usize| matches!(l.zones[i], Zone::Code | Zone::Escaped) && !matches!(l.text[i], '=' | ',');
        let mut i = w.start;
        while i < w.end {
            // `"$(cygpath -w "$PWD")"`: what stands in there is Bash's own.
            if l.text[i] == '$' && l.text.get(i + 1) == Some(&'(') {
                let mut depth = 0usize;
                let close = (i + 1..w.end).find(|k| {
                    match l.text[*k] {
                        '(' if l.zones[*k] == Zone::Code => depth += 1,
                        ')' if l.zones[*k] == Zone::Code => depth = depth.saturating_sub(1),
                        _ => return false,
                    }
                    depth == 0
                });
                i = close.map_or(w.end, |k| k + 1);
                continue;
            }
            if !bare(i) {
                i += 1;
                continue;
            }
            let end = (i..w.end).find(|n| !bare(*n)).unwrap_or(w.end);
            let stretch = i..end;
            i = end;
            // `\$`, `\&`: made plain for Bash. (`$(…)` was read by itself.)
            if stretch.clone().any(|k| l.zones[k] == Zone::Escaped && !l.text[k].is_whitespace()) || text(&stretch).contains("$(") {
                continue;
            }
            let t = l.slice(&stretch);
            let mut pieces: Vec<String> = vec![String::new()];
            let mut chars = t.char_indices().peekable();
            while let Some((at, c)) = chars.next() {
                let blank = c == '\\' && chars.peek().is_some_and(|(_, n)| n.is_whitespace());
                if let Some(piece) = pieces.last_mut() {
                    // (A blank inside a name stands without its backslash.)
                    if !blank || two || DRIVE.is_match(&t[at + 1..]) {
                        piece.push(c);
                    }
                }
                if blank {
                    if two || DRIVE.is_match(&t[at + 1..]) {
                        chars.next();
                        pieces.push(String::new());
                    } else if let Some(piece) = pieces.last_mut() {
                        piece.extend(chars.next().map(|(_, n)| n));
                    }
                }
            }
            let new: Vec<String> = pieces.iter().map(|piece| for_native(piece, turn(piece))).collect();
            let new = new.join(" ");
            if new != t {
                out.push((stretch, new));
            }
        }
    }
}

/// One unquoted piece of a word for a program of Windows, as Bash has to read
/// it.
fn for_native(piece: &str, turn: bool) -> String {
    // `C:\\a` was made plain already, `\\server\x` begins with two.
    let one = match piece.strip_prefix(r"\\").filter(|rest| !rest.starts_with(r"\\")) {
        Some(rest) => format!(r"\\{}", rest.replace(r"\\", r"\")),
        None => piece.replace(r"\\", r"\"),
    };
    let one = if turn { one.replace('/', r"\") } else { one };
    let plain = one.replace('\\', r"\\");
    if one.ends_with('\\') || one.contains(['*', '?']) || one.contains(char::is_whitespace) { format!("\"{plain}\"") } else { plain }
}

/// Unquoted `C:\a\b`, `.\a`, `src\main.py` in a word of a Bash command.
/// `named`: the word may be a path without a drive.
fn slashes(l: &Lexed, word: &Range<usize>, program: &str, named: bool, out: &mut Vec<(Range<usize>, String)>) {
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:[A-Za-z]:|\\\\[\w.-]+)\\"));
    static LOCAL: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:\.{1,2}|~|\$\{?\w+\}?)(?:\\[\w.@*$%~-]*)+$"));
    static NAMES: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[\w@.-]+(?:\\\w[\w.@*:-]+)+\\?$|^\\\w[\w.@-]+(?:\\[\w.@*-]*)*$"));
    static LONG: LazyLock<Regex> = LazyLock::new(|| pattern(r"\\[.@]?\w[\w.@-]|^\.{1,2}\\\w"));
    static ANY: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[\w@.~$%-][\w@.*?~$%-]*(?:\\[\w.@*?%-]*)+\s?$"));
    // The unquoted stretches: --out=C:\x, "$HOME"\x
    let bare = |n: usize| matches!(l.zones[n], Zone::Code | Zone::Escaped) && !matches!(l.text[n], '=' | ',' | '<' | '>');
    let mut i = word.start;
    while i < word.end {
        if !bare(i) {
            i += 1;
            continue;
        }
        let end = (i..word.end).find(|n| !bare(*n)).unwrap_or(word.end);
        // `<<-\EOF`, `<< E\OF`: the word that ends a here-document is no path.
        let front = l.text[..i].iter().rposition(|c| !matches!(c, ' ' | '\t' | '-')).map_or(0, |n| n + 1);
        if l.text[..front].ends_with(&['<', '<']) && !l.text[..front].ends_with(&['<', '<', '<']) {
            i = end;
            continue;
        }
        let t = l.slice(&(i..end));
        let after_quote = i > word.start && l.zones[i - 1] == Zone::Quoted;
        let names = || LONG.is_match(&t) && (LOCAL.is_match(&t) || NAMES.is_match(&t) && (after_quote || !t.starts_with('\\')));
        if DRIVE.is_match(&t) || named && (names() || FILES.contains(&program) && ANY.is_match(&t)) {
            // A space made plain stays so, unless the path ended there; `C:\\a`
            // was escaped already.
            let (path, space) = t.strip_suffix(char::is_whitespace).map_or((t.as_str(), ""), |p| (p, " "));
            let one = path.strip_prefix(r"\\").map_or_else(|| path.replace(r"\\", r"\"), |rest| format!(r"\\{}", rest.replace(r"\\", r"\")));
            let to = if NATIVE.contains(&program) || matches!(program, "start" | "notepad" | "cscript" | "wscript") { r"\\" } else { "/" };
            let new = one.replace(r"\ ", "\u{2}").replace('\\', to).replace('\u{2}', r"\ ");
            out.push((i..end, new + space));
        }
        i = end;
    }
}

/// Variables PowerShell has itself though they are written in capitals.
const POWERSHELL_OWN: &[&str] = &["HOME", "PWD", "PROFILE", "LASTEXITCODE", "PSHOME", "PID", "HOST", "ERROR", "ARGS", "INPUT", "MATCHES", "NULL", "TRUE", "FALSE", "PSVERSIONTABLE", "PSSCRIPTROOT"];

/// In `powershell -Command "… $_ …"` Bash would put its own (empty) variables
/// in: those of the script get a backslash, those Bash knows stay.
fn keep_variables(l: &Lexed, code: &[char], part: &Part, out: &mut Vec<(Range<usize>, String)>) {
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^-c(?:o|om|omm|omma|omman|ommand)?$"));
    static OF_BASH: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\$\((?:cygpath|dirname|basename|realpath|mktemp|seq|date \+)\b"));
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    let Some(i) = part.words.iter().position(|w| COMMAND.is_match(&text(w))) else { return };
    let (Some(first), Some(last)) = (part.words.get(i + 1), part.words.last()) else { return };
    let outside: String = code.iter().collect();
    let set_in_bash = |name: &str| pattern(&format!(r"(?m)(?:^|[\s;&|(])(?:{name}=|(?:for|read|read -r)\s+{name}\b)")).is_match(&outside);
    for s in l.strings.iter().filter(|s| s.start >= first.start && s.end <= last.end) {
        // A quote inside `$( )` belongs to Bash's reading of it.
        let nested = (s.start + 1..s.end - 1).any(|n| l.text[n] == '"' && l.text[n - 1] != '\\');
        let mut n = s.start + 1;
        while n < s.end - 1 {
            match l.text[n] {
                '\\' => n += 1,
                '`' => out.push((n..n, "\\".into())),
                '$' => {
                    let name: String = l.text[n + 1..s.end - 1].iter().skip_while(|c| **c == '{').take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
                    let next = l.text[n + 1];
                    let of_bash = match next {
                        '(' => {
                            let bash = nested || OF_BASH.is_match(&l.slice(&(n..s.end)));
                            if bash {
                                // Its own text is Bash's as well.
                                let mut depth = 0;
                                n = (n + 1..s.end - 1)
                                    .find(|k| {
                                        depth += i32::from(l.text[*k] == '(') - i32::from(l.text[*k] == ')');
                                        depth == 0
                                    })
                                    .unwrap_or(s.end - 1);
                            }
                            bash
                        }
                        '?' | '{' if name.is_empty() => false,
                        _ if name.is_empty() => true,
                        _ => {
                            let capitals = name != "_" && !name.contains(|c: char| c.is_ascii_lowercase()) && !name.starts_with(|c: char| c.is_ascii_digit());
                            capitals && !POWERSHELL_OWN.contains(&name.as_str()) || set_in_bash(&name)
                        }
                    };
                    if !of_bash {
                        out.push((n..n, "\\".into()));
                    }
                }
                _ => {}
            }
            n += 1;
        }
    }
}

/// `powershell -NoProfile -Command "…"` and nothing else.
pub struct Wrapper {
    /// `powershell` or `pwsh`.
    pub program: String,
    /// The options before the script.
    pub options: Vec<String>,
    /// The script, with the escapes of the outer quotes undone.
    pub script: String,
}

/// The script of a command that only starts PowerShell for it. It runs
/// directly: quoted once, not twice.
pub fn unwrapped(cmd: &str) -> Option<Wrapper> {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"(?i)^\s*(?:&\s*)?(powershell|pwsh)(?:\.exe)?((?:\s+-(?:nop\w*|noni\w*|nol\w*|sta|mta|(?:ep|ex\w*|inputformat|outputformat)\s+\w+))*)\s+(-c(?:o|om|omm|omma|omman|ommand)?\s+)?")
    });
    static AFTER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*(?:2>&1\s*)?$"));
    let head = HEAD.captures(cmd)?;
    let rest = &cmd[head.get(0)?.end()..];
    let quoted = rest.starts_with(['"', '\'']);
    // Without -Command 5.1 takes a script, 7 a file.
    if head.get(3).is_none() && !(quoted && head[1].eq_ignore_ascii_case("powershell")) {
        return None;
    }
    let script = if quoted {
        let (script, end) = unquoted(rest)?;
        if !AFTER.is_match(&rest[end..]) {
            return None;
        }
        script
    } else {
        // Behind a pipe the outer shell goes on.
        let l = Lexed::of_any_shell(rest);
        let code: String = l.code(false).iter().collect();
        if !l.whole || code.contains(['|', ';', '&', '<', '>', '\n', '`', '\\']) {
            return None;
        }
        rest.trim().to_string()
    };
    let trimmed = script.trim();
    if trimmed.is_empty() || trimmed == "-" || head.get(3).is_none() && trimmed.to_ascii_lowercase().ends_with(".ps1") {
        return None;
    }
    Some(Wrapper { program: head[1].to_ascii_lowercase(), options: head[2].split_whitespace().map(str::to_string).collect(), script })
}

/// The text of a quoted argument at the start of `s` and where it ends. The
/// quotes may have been written for Bash (`\"`, `\$`), for PowerShell (`` `" ``)
/// or for cmd.exe (`""`).
fn unquoted(s: &str) -> Option<(String, usize)> {
    let quote = s.chars().next()?;
    let mut out = String::new();
    let mut i = 1;
    if quote == '\'' {
        loop {
            let n = i + s[i..].find('\'')?;
            out.push_str(&s[i..n]);
            let after = &s[n + 1..];
            // 'it'\''s' and 'it''s'
            i = n + 1 + if after.starts_with(r"\''") { 3 } else if after.starts_with('\'') { 1 } else { return Some((out, n + 1)) };
            out.push('\'');
        }
    }
    let ticks = s.contains("`\"") && !s.contains("\\\"");
    let b = s.as_bytes();
    loop {
        let c = s[i..].chars().next()?;
        match c {
            '"' if b.get(i + 1) == Some(&b'"') => {
                out.push('"');
                i += 2;
            }
            '"' => return Some((from_environment(&out, s), i + 1)),
            '`' if ticks && matches!(b.get(i + 1), Some(b'"' | b'$' | b'`')) => {
                out.push(b[i + 1] as char);
                i += 2;
            }
            '\\' => {
                let run = b[i..].iter().take_while(|x| **x == b'\\').count();
                i += run;
                let next = b.get(i).copied();
                match next {
                    Some(q @ (b'"' | b'$' | b'`')) => {
                        out.extend(std::iter::repeat_n('\\', run / 2));
                        if run % 2 == 1 {
                            // A marker keeps `\$HOME` from being filled in below.
                            out.extend((q == b'$').then_some(HIDDEN));
                            out.push(q as char);
                            i += 1;
                        }
                    }
                    // '\\server\share' and -split '\\' mean both.
                    _ if run == 2 && out.ends_with(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ',' | '=')) => out.push_str(r"\\"),
                    _ => out.extend(std::iter::repeat_n('\\', run.div_ceil(2))),
                }
            }
            c => {
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
}

/// `$USERPROFILE` in double quotes was meant for Bash: its value stands in for
/// it, since PowerShell has no such variable.
fn from_environment(script: &str, written: &str) -> String {
    static NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x01?\$([A-Z][A-Z0-9_]+)\b"));
    let filled = NAME.replace_all(script, |c: &regex::Captures| {
        let set = || pattern(&format!(r"\${}\s*[-+*/]?=", &c[1])).is_match(written);
        let value = || std::env::var(&c[1]).ok().filter(|_| !super::shell_env::is_secret_name(&c[1]));
        match value() {
            Some(v) if !c[0].starts_with(HIDDEN) && !POWERSHELL_OWN.contains(&&c[1]) && !set() => v,
            _ => c[0].to_string(),
        }
    });
    filled.replace(HIDDEN, "")
}

// ----------------------------------------------------------------- the choice

pub fn pick(command: &str, asked: Option<&str>) -> Result<Picked, String> {
    pick_from(command, asked, &shells())
}

pub fn pick_from(command: &str, asked: Option<&str>, have: &Shells) -> Result<Picked, String> {
    let asked = asked.map(|a| a.trim().to_ascii_lowercase()).filter(|a| !a.is_empty() && a != "auto" && a != "default");
    let named = asked.is_some();
    let power = || {
        let text = as_run(command, Dialect::PowerShell);
        // Who writes `powershell -Command` means 5.1, which has other modules.
        let old = unwrapped(command).is_some_and(|w| w.program == "powershell");
        let kind = have.pwsh.clone().filter(|_| !old).map_or(ShellKind::PowerShell, ShellKind::Pwsh);
        let command = if kind == ShellKind::PowerShell { chains_for_ps51(&without_merge(&text)) } else { text.into_owned() };
        Picked { note: (!named).then(|| kind.label()), kind, command }
    };
    let cmd = || Picked { kind: ShellKind::Cmd, command: as_run(command, Dialect::Cmd).into_owned(), note: (!named).then_some("cmd.exe") };
    let bash = || {
        let kind = ShellKind::Bash(have.bash.clone()?);
        Some(Picked { note: (!named).then(|| kind.label()), kind, command: for_programs(&as_run(command, Dialect::Posix)) })
    };
    if let Some(a) = asked {
        let a = a.rsplit(['/', '\\']).next().unwrap_or(&a).trim_end_matches(".exe").to_string();
        return match a.as_str() {
            "cmd" => Ok(cmd()),
            "bash" | "sh" | "zsh" | "git_bash" | "git-bash" | "gitbash" => bash().ok_or_else(|| "Git Bash is not installed on this PC; write the command for PowerShell".to_string()),
            "powershell" | "pwsh" | "ps" => Ok(power()),
            other => Err(format!("unsupported shell '{other}'; use 'powershell', 'bash' (Git Bash) or 'cmd', or leave it out")),
        };
    }
    if unwrapped(command).is_some() {
        return Ok(power());
    }
    let l = Lexed::of_any_shell(command);
    let posix = have.bash.is_some() && surely_posix(&l);
    if !posix {
        let power_wanted = if l.whole { powershell(&l) } else if powershell_words(command) { Power::Surely } else { Power::No };
        if power_wanted == Power::Surely {
            return Ok(power());
        }
        // (PowerShell takes the quotes from `| find "x"`, which needs them.)
        let code = l.code(false);
        if cmd_signs(&l) || have.bash.is_none() && parts(&code).iter().any(|p| finds_text(&code, p)) {
            return Ok(cmd());
        }
        // (`type a.csv | findstr "Áo"` finds something only as `cat … | grep`.)
        let accents = || parts(&code).iter().any(|p| program(&l.slice(&p.words[0])) == "findstr" && findstr_as_grep(&l, p).is_some());
        if power_wanted == Power::Rather && !posix_signs(&l) && !(have.bash.is_some() && accents()) {
            return Ok(power());
        }
    }
    Ok(bash().unwrap_or_else(power))
}

/// Commands of Bash itself and its own tools: Git Bash hands them their words
/// as they are.
const OWN_TOOLS: &[&str] = &[
    "ls", "cat", "grep", "egrep", "fgrep", "find", "sed", "awk", "gawk", "cd", "pushd", "echo", "printf", "rm", "cp", "mv", "mkdir", "rmdir", "touch", "head", "tail", "test", "[", "[[", "sort", "uniq", "wc", "du", "df", "diff", "tar", "which", "type", "stat", "ln", "basename", "dirname",
    "realpath", "export", "source", ".", "bash", "sh", "for", "case", "in", "function", "read", "set", "local", "chmod", "tee", "cut", "tr", "file", "cygpath", "start", "ssh", "scp", "rsync", "perl", "less", "readlink", "mount", "return", "exit",
];
/// Programs that are told paths of another machine or container.
const ELSEWHERE: &[&str] = &["docker", "docker-compose", "podman", "kubectl", "wsl", "adb"];

/// Whether a command starts programs that may write in the old code page of
/// the console: all but Bash's own tools and those known to write UTF-8.
pub fn needs_code_page(cmd: &str) -> bool {
    const UTF8: &[&str] = &["git", "node", "npm", "npx", "pnpm", "yarn", "python", "python3", "pip", "pip3", "pytest", "cargo", "rustc", "go", "rg", "curl", "gh", "jq", "sleep", "true", "false", "seq", "env", "fi", "done", "esac", "wait"];
    let l = Lexed::new(cmd);
    let code = l.code(false);
    parts(&code).iter().any(|p| {
        let name = program(&code[p.words[0].clone()].iter().collect::<String>());
        !OWN_TOOLS.contains(&name.as_str()) && !UTF8.contains(&name.as_str())
    })
}

/// Folders that are there in Git Bash; other paths that begin with a `/` are
/// meant as they stand (`/home` is a page, too).
static THERE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/(?:[A-Za-z]|tmp|dev|proc|usr|etc|bin|mingw64|ucrt64)(?:/|$)"));

/// `ren src/a.txt b.txt` for Bash. It names the file anew where it lies and never
/// writes over another one; `mv` would take it out of its folder and do so. So
/// cmd.exe, whose command it is, does it. It gets the names in variables and
/// fills them in last of all: a blank, `&` or `%` in them is no sign to it, and
/// `*.txt` stays its own. (Its paths have backslashes.)
fn renaming(code: &[char], p: &Part) -> Option<[(Range<usize>, String); 3]> {
    const DOES: &str = r#" __q='"' MSYS2_ARG_CONV_EXCL='*' cmd /d /v:on /c 'ren !__q!!__a:/=\!!__q! !__q!!__b:/=\!!__q!'"#;
    let own = redirected(code, p.words.get(1..)?).0;
    let [from, to] = &own[..] else { return None };
    if from.start != p.words[1].start || to.start != p.words[2].start {
        return None;
    }
    Some([(p.words[0].start..from.start, "__a=".into()), (to.start..to.start, "__b=".into()), (to.end..to.end, DOES.into())])
}

/// What Bash needs to start programs of Windows. Git Bash turns every argument
/// that looks like a path into one of Windows (`/F` of `taskkill` into `F:/`,
/// `/etc/hosts` of `docker exec` into a file on this PC), and it finds no
/// `conda.bat` as `conda`. (Routes like `/api`: see [`keep_routes`].)
fn for_programs(cmd: &str) -> String {
    let l = Lexed::new(cmd);
    let code = l.code(false);
    let text = |r: &Range<usize>| code[r.clone()].iter().collect::<String>();
    // Who sets these variables has dealt with it.
    let settled = cmd.contains("MSYS");
    let mut edits = Vec::new();
    for p in parts(&code) {
        let head = text(&p.words[0]);
        if head == "ren" && !is_made(&code, "ren") {
            edits.extend(renaming(&code, &p).into_iter().flatten());
            continue;
        }
        if !head.contains(['/', '\\', '.', '$', HIDDEN]) {
            if let Some(file) = super::shell_env::script_only(&head) {
                edits.push((p.words[0].clone(), file));
            }
        }
        let started = &p.words[behind_starters(&p.words.iter().map(text).collect::<Vec<_>>())..];
        let name = program(&text(&started[0]));
        let args = &started[1..];
        if settled || OWN_TOOLS.contains(&name.as_str()) || args.iter().any(|w| text(w).starts_with("//")) {
            continue;
        }
        let front = p.words[0].start..p.words[0].start;
        if ELSEWHERE.contains(&name.as_str()) {
            let words: Vec<String> = args.iter().map(|w| l.slice(w).replace(['"', '\''], "")).collect();
            match far(&name, &words) {
                Far::Runs(ours) if words.iter().any(|w| w.contains(['/', '$', '`'])) => {
                    edits.push((front, "MSYS2_ARG_CONV_EXCL='*' ".to_string()));
                    edits.extend(ours.into_iter().filter_map(|(n, mount)| our_path(&l, args.get(n)?, mount)));
                }
                Far::Works(theirs) => {
                    let theirs: Vec<String> = theirs.into_iter().filter_map(|n| Some(literal(&l, args.get(n)?))).filter(|w| path_in(w).is_some_and(|at| THERE.is_match(&w[at..]))).collect();
                    if !theirs.is_empty() {
                        let all: Vec<String> = routes(&l).0.into_iter().chain(theirs.iter().filter_map(|w| exclusion(w))).collect();
                        edits.push((front, format!("MSYS2_ARG_CONV_EXCL='{}' ", all.join(";"))));
                    }
                }
                Far::Runs(_) => {}
            }
            continue;
        }
        let rest = |i: usize| unquoted_from(&l, i);
        if NATIVE.contains(&name.as_str()) {
            // Where a path or a switch begins in a word: "/x", --base=/x
            let paths: Vec<usize> = args
                .iter()
                .filter_map(|w| {
                    let from = if l.text[w.start] == '-' { w.clone().find(|i| l.text[*i] == '=')? + 1 } else { w.start };
                    let from = from + usize::from(matches!(l.at(from), Some('"' | '\'')));
                    (from < w.end && l.text[from] == '/').then_some(from)
                })
                .collect();
            let switch = |i: usize| !rest(i)[1..].contains('/') && rest(i).len() > 1;
            if paths.iter().any(|i| switch(*i) || !THERE.is_match(&rest(*i))) {
                edits.push((front, "MSYS_NO_PATHCONV=1 ".to_string()));
                edits.extend(paths.into_iter().filter(|i| !switch(*i)).filter_map(|i| in_windows_words(&l, i)));
            }
        } else if args.iter().any(|w| matches!(l.slice(w).as_str(), "/" | "\"/\"" | "'/'")) {
            // The route `/`: to leave it alone is to leave all alone that
            // begins with a `/`, so the others are turned here.
            let all: Vec<String> = routes(&l).0.into_iter().chain(["/".to_string()]).collect();
            edits.push((front, format!("MSYS2_ARG_CONV_EXCL='{}' ", all.join(";"))));
            edits.extend(args.iter().filter_map(|w| in_windows_words(&l, w.start + usize::from(matches!(l.text[w.start], '"' | '\'')))));
        }
    }
    edits.retain(|(r, _)| r.end <= l.sure);
    edited(&l.text, edits)
}

fn unquoted_from(l: &Lexed, i: usize) -> String {
    l.text[i..].iter().take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'')).collect()
}

/// `/c/x` and `/tmp/x` that begin at `i`, for a program that is told no paths
/// of Git Bash.
fn in_windows_words(l: &Lexed, i: usize) -> Option<(Range<usize>, String)> {
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/([A-Za-z])(?:/|$)"));
    static TEMP: LazyLock<Regex> = LazyLock::new(|| pattern(r"^/tmp(?:[^\w.-]|$)"));
    let rest = unquoted_from(l, i);
    if let Some(c) = DRIVE.captures(&rest) {
        return Some((i..i + c[0].len(), format!("{}:/", c[1].to_ascii_uppercase())));
    }
    TEMP.is_match(&rest).then(|| (i..i + 4, std::env::temp_dir().to_string_lossy().trim_end_matches('\\').replace('\\', "/")))
}

/// Where the program stands that a command is about: behind `winpty`,
/// `env A=1`, `timeout 5`, `xargs -n1`.
fn behind_starters(words: &[String]) -> usize {
    let mut at = 0;
    while words.get(at).is_some_and(|w| matches!(program(w).as_str(), "winpty" | "env" | "timeout" | "nohup" | "command" | "exec" | "xargs" | "nice" | "sudo")) {
        let skip = words[at + 1..].iter().take_while(|w| w.starts_with('-') || w.starts_with(|c: char| c.is_ascii_digit()) || is_assignment(w)).count();
        if at + 1 + skip >= words.len() {
            break;
        }
        at += 1 + skip;
    }
    at
}

/// A word as the program gets it, up to the first part only Bash knows
/// (`$x`, a wildcard, `~`).
fn literal(l: &Lexed, word: &Range<usize>) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut i = word.start;
    while i < word.end {
        let c = l.text[i];
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => out.push(c),
            (None, '"' | '\'') => quote = Some(c),
            (_, '$' | '`') | (None, '*' | '?' | '[' | '{') => break,
            (None, '~') if i == word.start => break,
            (_, '\\') => {
                i += 1;
                let next = l.at(i).filter(|_| i < word.end);
                if quote.is_some() && !matches!(next, Some('$' | '`' | '"' | '\\')) {
                    out.push('\\');
                }
                out.extend(next);
            }
            (_, c) => out.push(c),
        }
        i += 1;
    }
    out
}

/// Where Git Bash may see a path in an argument: `/x`, `--base=/x`, `A=/x`,
/// `-p/x`, `@/x`, `(/x)`, but not `a/b`, `./x`, `http://x`, `web:/x`, `x: /y`.
fn path_in(arg: &str) -> Option<usize> {
    let at = arg.find('/')?;
    let front = &arg[..at];
    if front.contains(char::is_whitespace) {
        return None;
    }
    let option = front.len() == 2 && front.starts_with('-') && front.ends_with(|c: char| c.is_ascii_alphabetic());
    (option || !front.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | ':' | '\\' | '~'))).then_some(at)
}

/// How a word is named to Git Bash as one to leave alone: by its beginning.
fn exclusion(word: &str) -> Option<String> {
    let end = word.find([';', '\'', '\n']).unwrap_or(word.len());
    let short: String = word[..end].chars().take(80).collect();
    // (`/` alone would mean every path.)
    path_in(&short).filter(|_| short != "/").map(|_| short)
}

/// What stands for a route in a command, not for a folder: the beginnings of
/// such words, and the variables that are set to one (`BASE_PATH=/docs`).
fn routes(l: &Lexed) -> (Vec<String>, Vec<String>) {
    let code = l.code(false);
    let special = |c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '`');
    let (mut words, mut names, mut folders): (Vec<String>, Vec<String>, Vec<String>) = Default::default();
    // `cmd //c` is how Bash users write `/c`.
    let doubled = |r: Range<usize>| code[r].windows(2).any(|c| c == ['/', '/']);
    let escapes = (0..code.len()).any(|n| (n == 0 || special(code[n - 1])) && doubled(n..(n + 2).min(code.len())));
    let mut i = 0;
    while i < code.len() {
        if special(code[i]) {
            i += 1;
            continue;
        }
        let end = (i..code.len()).find(|n| special(code[*n])).unwrap_or(code.len());
        let word = literal(l, &(i..end));
        // (A server's name stays anyway. In quotation marks two slashes are
        // meant: `rg "// TODO"`, `"//h1"`; Git Bash would take one away.)
        let escaped = escapes || doubled(i..end);
        i = end;
        let Some(at) = path_in(&word).filter(|at| !(escaped && word[*at..].starts_with("//")) && !word.starts_with("MSYS")) else { continue };
        let name = word.split_once('=').map(|(n, _)| n).filter(|_| is_assignment(&word)).map(|n| format!("{n}="));
        if THERE.is_match(&word[at..]) {
            folders.extend(name);
            continue;
        }
        for (list, new) in [(&mut names, name), (&mut words, exclusion(&word))] {
            if let Some(n) = new.filter(|n| !list.contains(n)) {
                list.push(n);
            }
        }
    }
    names.retain(|n| !folders.contains(n));
    words.truncate(60);
    (words, names)
}

/// Said before a command so that Git Bash leaves the routes in it alone: it
/// would make `C:/Program Files/Git/docs` of `/docs`, in the arguments of a
/// program (`--base=/docs`) and in its variables (`BASE_PATH=/docs`). (What the
/// command says itself about it comes later, and counts.)
pub fn keep_routes(cmd: &str) -> Option<String> {
    if !cmd.contains('/') {
        return None;
    }
    let (words, names) = routes(&Lexed::new(cmd));
    let set = |name: &str, list: Vec<String>| if list.is_empty() { String::new() } else { format!(" {name}='{}'", list.join(";")) };
    let both = set("MSYS2_ARG_CONV_EXCL", words) + &set("MSYS2_ENV_CONV_EXCL", names);
    (!both.is_empty()).then(|| format!("export{both}"))
}

/// What the words behind a program like `docker` name.
enum Far {
    /// It runs something over there: every path is one there, but for these
    /// words (`true`: `/c/x:/app`, only the front is a path here).
    Runs(Vec<(usize, bool)>),
    /// Paths are those of this PC, but for these words.
    Works(Vec<usize>),
}

/// Which words of `docker`, `kubectl`, `adb` … are paths here and which over
/// there. (`docker exec web cat /etc/hosts`; `docker build -f /tmp/Dockerfile`.)
fn far(name: &str, args: &[String]) -> Far {
    const OURS: &[&str] = &["-f", "--file", "--filename", "-k", "--kustomize", "--env-file", "--label-file", "--cidfile", "--project-directory", "--config", "--kubeconfig", "-v", "--volume", "--mount"];
    const THEIRS: &[&str] = &["-e", "--env", "--build-arg", "--label", "--from-literal", "-w", "--workdir", "--entrypoint"];
    // Options without a value. (Letters that stand together, `-it`, as well.)
    const ALONE: &[&str] = &["--rm", "--init", "--privileged", "--read-only", "--detach", "--interactive", "--tty", "--stdin", "--publish-all", "--no-healthcheck", "--no-deps", "--no-cache", "--quiet", "--debug", "--service-ports", "--all-namespaces", "--pull"];
    // Words in front of the command itself.
    const GROUPS: &[&str] = &["compose", "container", "image", "buildx", "builder"];
    if name == "wsl" {
        return Far::Runs(Vec::new());
    }
    let (mut ours, mut theirs, mut words) = (Vec::new(), Vec::new(), Vec::new());
    let mut sub = "";
    let mut runs = false;
    let mut i = 0;
    while let Some(a) = args.get(i).filter(|a| *a != "--") {
        if a.starts_with('-') && a.len() > 1 {
            let option = a.split_once('=').map_or(a.as_str(), |(o, _)| o);
            let alone = ALONE.contains(&option) || !a.starts_with("--") && a[1..].chars().all(|c| "itdPqTDA".contains(c));
            let value = if a.starts_with("--") && a.contains('=') { Some(i) } else { Some(i + 1).filter(|v| !alone && args.get(*v).is_some_and(|n| !n.starts_with('-'))) };
            if let Some(v) = value {
                if name != "adb" && OURS.contains(&option) {
                    ours.push((v, matches!(option, "-v" | "--volume" | "--mount")));
                } else if THEIRS.contains(&option) {
                    theirs.push(v);
                }
            }
            i = value.unwrap_or(i) + 1;
            continue;
        }
        if sub.is_empty() {
            if name == "adb" || !GROUPS.contains(&a.as_str()) {
                sub = a;
                runs = matches!(sub, "exec" | "run" | "debug") || sub == "create" && name != "kubectl";
            }
            if name == "adb" && matches!(sub, "shell" | "exec-out" | "exec-in") {
                return Far::Runs(ours);
            }
        } else if runs && !(name == "kubectl" && args[i..].iter().any(|a| a == "--")) {
            // The container: what follows runs in it. (`kubectl exec pod -c app -- ls`)
            break;
        } else {
            words.push(i);
        }
        i += 1;
    }
    if runs {
        return Far::Runs(ours);
    }
    match (name, sub, words.split_last()) {
        ("adb", "push", Some((last, _))) | ("adb", "pull", Some((last, []))) => theirs.push(*last),
        ("adb", "pull", Some((_, front))) => theirs.extend(front),
        _ => {}
    }
    Far::Works(theirs)
}

/// A path of this PC among words that stay as they are: the value of
/// `--env-file`, the front of `-v /c/x:/app` (`mount`).
fn our_path(l: &Lexed, word: &Range<usize>, mount: bool) -> Option<(Range<usize>, String)> {
    let raw = l.slice(word);
    // `--env-file=/c/x`, `type=bind,source=/c/x,target=/app`
    let source = ["source=", "src="].iter().find_map(|n| raw.find(n).map(|i| i + n.len())).filter(|_| mount);
    let value = source.or_else(|| raw.find('=').filter(|_| raw.starts_with("--")).map(|i| i + 1)).unwrap_or(0);
    let from = word.start + raw[..value].chars().count();
    let start = from + usize::from(matches!(l.at(from), Some('"' | '\'')));
    if start >= word.end || mount && source.is_none() && !raw[value..].contains(':') {
        return None;
    }
    if let Some(turned) = in_windows_words(l, start) {
        return Some(turned);
    }
    // Only Bash knows what `~/x`, `"$PWD/.env"` and `$(pwd):/app` are. (It would
    // say `/c/x`, and `/tmp/x` for what lies in Windows' temp folder.)
    let bare = l.zones[start] == Zone::Code;
    let opens = |c: char| if c == '~' { bare } else { matches!(c, '$' | '`') && (bare || l.strings.iter().any(|s| s.contains(&start))) };
    if !opens(l.text[start]) {
        return None;
    }
    if !mount {
        return Some((from..word.end, format!("\"$(cygpath -m {})\"", l.slice(&(from..word.end)))));
    }
    // Of a mount the part in front of its first `/` or `:`.
    let (mut depth, mut end) = (0, start);
    while end < word.end && (depth > 0 || !matches!(l.text[end], '/' | ':' | ',' | '"')) {
        depth += i32::from(matches!(l.text[end], '(' | '{')) - i32::from(matches!(l.text[end], ')' | '}'));
        end += 1;
    }
    let known = l.slice(&(start..end));
    if depth != 0 || known.matches('`').count() % 2 == 1 {
        return None;
    }
    let turned = if known == "~" { "$(cygpath -m ~)".to_string() } else { format!("$(cygpath -m \"{known}\")") };
    Some((start..end, if bare { format!("\"{turned}\"") } else { turned }))
}

/// Said behind a program whose log got such an error record (see
/// [`without_merge`]): `$?` is false then although it worked, only its exit code
/// is right. The assignment makes `$?` true, an `if` that does nothing leaves it
/// alone. (Putting something else in the place of a `$?` would do for the first
/// one only: in `if ($?) { a }; if (-not $?) { b }` both ask about the program.)
const LOGGED: &str = "; if(-not $? -and $Error.Count -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*' -and $LASTEXITCODE -eq 0){$null=1}";

/// Windows PowerShell 5.1 wraps what a program writes to stderr in error
/// records under `2>&1`. PUNI reads both anyway, so a merge at the end of a
/// statement goes, unless its output is kept (`$x = …`, `( … )`, `> a.log`).
///
/// Still open: under `$ErrorActionPreference = 'Stop'` the first such record ends
/// the script, under 'SilentlyContinue' they are dropped. There a log goes
/// without what went to stderr, and PUNI at least reads it. (With 'Continue' in a
/// block around the program the log would be whole, but behind that block `$?` is
/// true, also when the program failed.)
fn without_merge(cmd: &str) -> Cow<'_, str> {
    const MERGE: [char; 4] = ['2', '>', '&', '1'];
    // (The first group: the one value under which nothing is lost.)
    static PREFERRED: LazyLock<Regex> = LazyLock::new(|| pattern(r#"(?i)\bErrorActionPreference[ \t]*(?:=|-Value\b)?[ \t]*(?:\[[\w.]+\]::)?['"]?(?:(continue|2)|stop|inquire|silentlycontinue|ignore|[0134])\b"#));
    if !cmd.contains("2>&1") {
        return Cow::Borrowed(cmd);
    }
    let text: Vec<char> = cmd.chars().collect();
    let Some(code) = powershell_code(&text) else { return Cow::Borrowed(cmd) };
    let mut edits = Vec::new();
    let (mut depth, mut from) = (0i32, 0);
    let preferred: Vec<(usize, bool)> = PREFERRED.captures_iter(cmd).filter_map(|c| Some((cmd[..c.get(0)?.start()].chars().count(), c.get(1).is_none()))).collect();
    // Whether the output goes to a file, and whether a record would be lost.
    let (mut to_file, mut lost) = (false, false);
    for i in 0..code.len() {
        match code[i] {
            '(' | '{' => depth += 1,
            ')' | '}' => depth -= 1,
            ';' | '\n' => (from, to_file) = (i + 1, false),
            '|' | '&' if depth == 0 && code.get(i + 1) == Some(&code[i]) => to_file = false,
            '|' if depth == 0 => to_file = false,
            // (`2> a.log` is another matter, `*> a.log` has both already.)
            '>' if depth == 0 && !matches!(code.get(i + 1), Some('>' | '&')) && !(i > 0 && matches!(code[i - 1], '2'..='6')) => {
                let name: String = code[i + 1..].iter().skip_while(|c| **c == ' ').take(5).collect();
                to_file = !name.eq_ignore_ascii_case("$null");
            }
            // (What a block sets may hold behind it or not.)
            'E' | 'e' => lost = preferred.iter().find(|p| p.0 == i).map_or(lost, |p| p.1 || lost && depth > 0),
            '2' if depth == 0 && code[i..].starts_with(&MERGE) => {
                let after = code[i + 4..].iter().position(|c| !matches!(c, ' ' | '\t' | '\r')).map(|n| i + 4 + n);
                let ends = after.is_none_or(|a| matches!(code[a], ';' | '\n') || matches!(code[a], '&' | '|') && code.get(a + 1) == Some(&code[a]));
                if ends && to_file && !lost {
                    // (`&&` goes by the exit code.)
                    if after.is_some_and(|a| matches!(code[a], ';' | '\n')) && text[i..].windows(2).any(|w| w == ['$', '?']) {
                        edits.push((i + 4..i + 4, LOGGED.to_string()));
                    }
                } else if ends && code[from..i].iter().find(|c| !c.is_whitespace()) != Some(&'$') {
                    edits.push((i..i + 4, String::new()));
                }
            }
            _ => {}
        }
    }
    Cow::Owned(edited(&text, edits))
}

/// A command written to run behind the shell (`server &`, `nohup server &`),
/// without that: PUNI keeps it in a session of its own, where it can be watched
/// and stopped. `None` when only a part of the line is sent away.
pub fn detached(cmd: &str) -> Option<String> {
    let l = Lexed::new(cmd);
    let code: String = l.code(true).iter().collect();
    let body = code.trim_end();
    let body = body.strip_suffix("disown").map_or(body, str::trim_end);
    let kept = body.strip_suffix('&').filter(|b| !b.ends_with(['&', '\\', '>', '|']))?;
    if !l.whole || l.zones.contains(&Zone::Heredoc) || behind_background(&code[..kept.len()]).is_some() {
        return None;
    }
    let keep: Vec<char> = kept.chars().collect();
    let nohup = parts(&keep).into_iter().last().filter(|p| p.words.len() > 1 && keep[p.words[0].clone()].iter().eq(['n', 'o', 'h', 'u', 'p'].iter()));
    let edits = nohup.map(|p| (p.words[0].start..p.words[1].start, String::new())).into_iter().collect();
    Some(edited(&l.text[..keep.len()], edits).trim_end().to_string()).filter(|t| !t.is_empty())
}

/// Where the commands begin that run behind the last `&` of Bash.
fn behind_background(code: &str) -> Option<usize> {
    let b = code.as_bytes();
    (0..b.len()).rev().find(|i| b[*i] == b'&' && !matches!(b.get(i + 1), Some(b'&' | b'>')) && (*i == 0 || !matches!(b[i - 1], b'&' | b'>' | b'<' | b'\\' | b'|'))).map(|i| i + 1)
}

// ---------------------------------------------------- && and || for 5.1

/// Rewrites `a && b || c` with what Windows PowerShell 5.1 has. `__ok` tells
/// whether the command before worked: by its exit code when it was a program
/// (5.1 takes any output on stderr for an error), else by `$?`.
pub fn chains_for_ps51(cmd: &str) -> String {
    if !has_chain(cmd) {
        return cmd.to_string();
    }
    let chars: Vec<char> = cmd.chars().collect();
    let mut at = 0;
    match rewrite(&chars, &mut at, None) {
        Some(body) => {
            // (`using …` and `param(…)` have to stay in front of everything.)
            let (first, rest) = body.split_at(first_place(&body).unwrap_or(0));
            let first = if first.is_empty() { String::new() } else { format!("{first}\n") };
            format!("{first}function __ok($q){{if($null -ne $global:LASTEXITCODE){{$global:LASTEXITCODE -eq 0}}else{{$q}}}}\n{rest}")
        }
        None => cmd.to_string(),
    }
}

/// The statements up to `close`, rewritten. `None` when the quoting is broken.
fn rewrite(c: &[char], at: &mut usize, close: Option<char>) -> Option<String> {
    let mut out = String::new();
    let mut parts: Vec<(char, String)> = Vec::new();
    let mut cur = String::new();
    let mut op = ' ';
    fn emit(parts: &mut Vec<(char, String)>, op: &mut char, cur: &mut String, out: &mut String, more: bool) {
        parts.push((*op, std::mem::take(cur)));
        *op = ' ';
        if parts.len() == 1 {
            out.push_str(&parts[0].1);
        } else {
            for (i, (o, text)) in parts.iter().enumerate() {
                // `git log | select -First 1 && …` goes on, as in Bash; what
                // does more than look has not finished.
                let looks = command_risk::cut_by_select(text).is_some_and(|all| all.iter().all(|w| super::shell_pipes::only_looks(w)));
                let ok = if looks { "$__r=$?; if($global:LASTEXITCODE -eq -1){$global:LASTEXITCODE=0}; $__t=__ok $__r" } else { "$__t=__ok $?" };
                let run = format!("$global:LASTEXITCODE=$null; {}; {ok}", text.trim());
                match (i, o) {
                    (0, _) => out.push_str(&run),
                    (_, '&') => out.push_str(&format!("; if($__t){{ {run} }}")),
                    _ => out.push_str(&format!("; if(-not $__t){{ {run} }}")),
                }
            }
            if more {
                out.push_str("; $__t=$null");
            }
        }
        parts.clear();
    }
    while *at < c.len() {
        let x = c[*at];
        if Some(x) == close {
            *at += 1;
            emit(&mut parts, &mut op, &mut cur, &mut out, false);
            return Some(out);
        }
        let next = c.get(*at + 1).copied();
        match x {
            '\'' => {
                cur.push(x);
                *at += 1;
                loop {
                    let q = *c.get(*at)?;
                    cur.push(q);
                    *at += 1;
                    if q == '\'' {
                        break;
                    }
                }
            }
            '"' => {
                cur.push(x);
                *at += 1;
                loop {
                    let q = *c.get(*at)?;
                    cur.push(q);
                    *at += 1;
                    if q == '`' {
                        cur.push(*c.get(*at)?);
                        *at += 1;
                    } else if q == '"' {
                        break;
                    }
                }
            }
            '@' if matches!(next, Some('\'' | '"')) => {
                let q = next?;
                loop {
                    let ch = *c.get(*at)?;
                    cur.push(ch);
                    *at += 1;
                    if ch == '\n' && c.get(*at) == Some(&q) && c.get(*at + 1) == Some(&'@') {
                        cur.push(q);
                        cur.push('@');
                        *at += 2;
                        break;
                    }
                }
            }
            '`' => {
                cur.push(x);
                *at += 1;
                if let Some(n) = c.get(*at) {
                    cur.push(*n);
                    *at += 1;
                }
            }
            '#' if cur.is_empty() || cur.ends_with(char::is_whitespace) => {
                // Comments go: the line break after them may become a ';'.
                while c.get(*at).is_some_and(|n| *n != '\n') {
                    *at += 1;
                }
            }
            '(' | '{' => {
                cur.push(x);
                *at += 1;
                let end = if x == '(' { ')' } else { '}' };
                cur.push_str(&rewrite(c, at, Some(end))?);
                cur.push(end);
            }
            '&' | '|' if next == Some(x) => {
                parts.push((op, std::mem::take(&mut cur)));
                op = x;
                *at += 2;
                // A chain may go on in the next line.
                while c.get(*at).is_some_and(|n| n.is_whitespace()) {
                    *at += 1;
                }
            }
            ';' | '\n' => {
                *at += 1;
                emit(&mut parts, &mut op, &mut cur, &mut out, true);
                out.push(x);
            }
            _ => {
                cur.push(x);
                *at += 1;
            }
        }
    }
    if close.is_some() {
        return None;
    }
    emit(&mut parts, &mut op, &mut cur, &mut out, false);
    Some(out)
}

// ------------------------------------------------------------------ servers

/// A command that stays up until it is stopped. Judged by the programs it runs
/// and their arguments: `npx vite` is a server, `npx vitest` and `npm i vite`
/// are not.
pub fn is_server(cmd: &str) -> bool {
    let dialect = pick(cmd, None).map_or(Dialect::PowerShell, |p| p.dialect());
    let text = as_run(cmd, dialect);
    // Behind `server & …` the last commands decide how long the line runs.
    let tail = goes_on_behind(&text, dialect);
    command_risk::runs(tail.as_deref().unwrap_or(&text), dialect, None).iter().any(|r| {
        let words: Vec<String> = std::iter::once(&r.head).chain(&r.args).map(|w| w.text.to_lowercase()).collect();
        stays_up(&words)
    })
}

/// What runs behind the last `server & …` of a line for Bash. Nothing when that
/// only waits for the programs in the background (`api & web & wait`): the line
/// lasts as long as they do.
fn goes_on_behind(text: &str, dialect: Dialect) -> Option<String> {
    let code = Some(Lexed::new(text).code(true).iter().collect::<String>()).filter(|_| dialect == Dialect::Posix)?;
    let n = code[..behind_background(&code)?].chars().count();
    let tail = Some(text.chars().skip(n).collect::<String>()).filter(|t| !t.trim().is_empty())?;
    let segs: Vec<_> = command_risk::segments(&tail, dialect).0.into_iter().filter(|s| !s.inner).collect();
    // `echo $!; PID=$!; wait $PID`
    let at_once = |w: &str| is_assignment(w) || matches!(w, "echo" | "printf" | "disown" | "trap" | "true" | ":");
    let first = segs.iter().map(|s| s.words.first().map_or("", |w| w.text.trim_end_matches([')', '}']))).find(|w| !at_once(w));
    Some(tail).filter(|_| first != Some("wait"))
}

/// Whether a line is over when its own work is, whatever a server in it prints:
/// it does something else beside one it has sent to the background (`node
/// server.js & sleep 5; curl …`), or it ends with tests or a build. Tests may
/// start a server of their own and say nothing for a while.
pub fn ends_by_itself(cmd: &str) -> bool {
    let dialect = pick(cmd, None).map_or(Dialect::PowerShell, |p| p.dialect());
    if goes_on_behind(&as_run(cmd, dialect), dialect).is_some() {
        return true;
    }
    let runs: Vec<Vec<String>> = command_risk::runs(cmd, dialect, None).iter().map(|r| r.words().into_iter().map(str::to_string).collect()).collect();
    // What stands behind it changes nothing: `npm test; echo $?`, `npm test |
    // tail -20`, `npm test | Select-Object -Last 20`.
    let aside = |w: &[String]| {
        let head = w[0].to_ascii_lowercase();
        super::shell_pipes::only_looks(w) || matches!(head.as_str(), "wait" | "exit" | "$lastexitcode" | "$?") || ["select", "write-", "out-"].iter().any(|p| head.starts_with(p))
    };
    let last = runs.iter().rfind(|w| !aside(w));
    last.is_some_and(|w| check_commands::is_check(w)) || runs.iter().flatten().any(|w| matches!(w.as_str(), "start-server-and-test" | "start-test"))
}

/// [`is_server`] for the words of one command.
fn stays_up(words: &[String]) -> bool {
    let Some(at) = words.iter().position(|w| !is_assignment(w) && !matches!(w.as_str(), "cross-env" | "env" | "sudo" | "nohup" | "exec" | "winpty" | "&")) else { return false };
    let name = program(&words[at]);
    let name = [".cmd", ".bat", ".ps1", ".py"].iter().find_map(|e| name.strip_suffix(e)).unwrap_or(&name);
    let args = &words[at + 1..];
    let has = |list: &[&str]| args.iter().any(|a| list.contains(&a.as_str()));
    if has(&["--help", "--version", "--detach", "--watch=false", "--no-watch", "--watchall=false"]) {
        return false;
    }
    // Behind a runner: `npx -y vite`, `uv run uvicorn app:app`.
    let behind = |from: usize| args.iter().skip(from).position(|a| !a.starts_with('-')).is_some_and(|i| stays_up(&args[from + i..]));
    let plain: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with('-')).collect();
    let first = plain.first().copied().unwrap_or("");
    let place = |word: &str| args.iter().position(|a| a == word).unwrap_or(0) + 1;
    let watches = has(&["--watch", "--watchall"]);
    match name {
        "npx" | "bunx" | "pnpx" | "uvx" => behind(0),
        "npm" | "pnpm" | "yarn" | "bun" => {
            const VALUED: &[&str] = &["--prefix", "--filter", "-f", "-c", "--dir", "-w", "--workspace", "--cwd"];
            let word = |n: usize| args.iter().enumerate().filter(|(i, a)| !a.starts_with('-') && (*i == 0 || !VALUED.contains(&args[i - 1].as_str()))).map(|(_, a)| a.as_str()).nth(n).unwrap_or("");
            match word(0) {
                "exec" | "x" | "dlx" => behind(place(word(0))),
                "run" | "run-script" => is_server_script(word(1)),
                "start" => true,
                "" | "install" | "i" | "add" | "ci" | "create" | "init" | "remove" | "update" => false,
                "test" | "t" => watches,
                other => name != "npm" && is_server_script(other),
            }
        }
        "uv" | "poetry" | "pipenv" | "pdm" | "hatch" | "rye" | "pixi" => first == "run" && behind(place("run")),
        "python" | "python3" | "py" => match args.iter().position(|a| a == "-m") {
            Some(m) => stays_up(&args[m + 1..]),
            None => has(&["runserver"]),
        },
        "vite" => !matches!(first, "build" | "optimize"),
        "next" | "nuxt" | "nuxi" | "astro" | "vercel" | "netlify" | "wrangler" | "expo" | "remix" => matches!(first, "dev" | "start" | "preview"),
        "ng" | "mkdocs" | "jekyll" | "trunk" | "ollama" | "gatsby" => matches!(first, "serve" | "develop"),
        "hugo" => matches!(first, "server" | "serve"),
        "rails" => matches!(first, "s" | "server"),
        "firebase" => matches!(first, "serve" | "emulators:start"),
        "caddy" => matches!(first, "run" | "file-server"),
        "flask" | "streamlit" => plain.contains(&"run"),
        "jupyter" => matches!(first, "" | "lab" | "notebook" | "server"),
        "storybook" => matches!(first, "" | "dev"),
        "php" => has(&["-s"]) || first.ends_with("artisan") && plain.contains(&"serve"),
        "cargo" | "dotnet" | "tsx" | "bacon" => first == "watch",
        "docker" | "docker-compose" | "podman" => (name == "docker-compose" || first == "compose") && plain.contains(&"up") && !has(&["-d"]),
        "webpack" if first == "serve" => true,
        "tsc" | "webpack" | "rollup" | "esbuild" | "sass" | "tailwindcss" | "postcss" | "tsup" | "babel" => watches || has(&["-w"]),
        "nodemon" | "ts-node-dev" | "http-server" | "json-server" | "live-server" | "webpack-dev-server" | "serve" | "browser-sync" | "http.server" | "uvicorn" | "gunicorn" | "hypercorn" | "waitress-serve" | "daphne" | "gradio" | "mongod" | "redis-server" | "ngrok" | "air" | "logcat" => true,
        "cloudflared" => first == "tunnel",
        "adb" => first == "logcat",
        "tail" => has(&["-f", "--follow"]) || args.iter().any(|a| a.starts_with("--follow=") || a.starts_with("-f") || a.starts_with("-n") && a.ends_with('f')),
        "get-content" | "gc" | "cat" | "type" => has(&["-wait"]),
        "ping" => has(&["-t"]),
        "node" | "deno" | "vitest" | "jest" | "mocha" | "ava" | "nx" | "turbo" | "stylus" | "swc" | "chokidar" | "parcel" | "tauri" | "pytest-watch" | "ptw" => watches || name.starts_with("ptw") || name == "pytest-watch",
        _ => false,
    }
}

/// `dev`, `start:api`, `test:watch`, but not `build:dev`.
fn is_server_script(name: &str) -> bool {
    let parts: Vec<&str> = name.split([':', '-', '_', '.']).collect();
    let any = |list: &[&str]| parts.iter().any(|p| list.contains(p));
    any(&["watch"]) || any(&["dev", "develop", "start", "serve", "server", "preview", "storybook"]) && !any(&["build", "test", "tests", "check", "lint", "stop", "install", "setup", "clean", "generate", "migrate", "seed", "e2e", "deps"])
}

/// What only a program says that waits for connections itself. An address or
/// "ready" is in the output of tests, clients and builds, too.
const LISTENS: &[&str] = &["listening on", "listening at", "server running", "serving http on", "running on http", "started server", "application startup complete"];
const SERVES: &[&str] = &["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:", "ready in", "ready on", "server is running", "server started", "running on port", "started on port"];

fn says(output: &str, lists: &[&[&str]]) -> bool {
    // (A client that found none asks: "Is the server running on that host?")
    let l = output.to_lowercase().replace("is the server running", "");
    lists.iter().flat_map(|list| list.iter()).any(|m| l.contains(m))
}

/// What servers print once they can be used.
pub fn says_ready(output: &str) -> bool {
    says(output, &[LISTENS, SERVES, &["compiled successfully"]]) || says_watching(output)
}

/// ... without what the build in front of one says (`npm run build && npm start`).
pub fn says_serving(output: &str) -> bool {
    says(output, &[LISTENS, SERVES])
}

/// ... only what it says of itself.
pub fn says_listening(output: &str) -> bool {
    says(output, &[LISTENS])
}

/// What programs print that wait for files to change (`tsc --watch`). Django
/// says "Watching for file changes with StatReloader" before its server is up,
/// and also when that then fails.
pub fn says_watching(output: &str) -> bool {
    const WATCHES: &str = "watching for file changes";
    let l = output.to_lowercase();
    l.match_indices(WATCHES).any(|(i, _)| !l[i + WATCHES.len()..].starts_with(" with "))
}

/// The command that ends the last pipeline of a line for Bash, when it stops
/// reading as soon as it has enough (`| head`, `| grep -m1`, `| sed 5q`). When
/// what was to run only behind it (`&&`) follows, that one may be meant, too.
fn stops_early(cmd: &str) -> Option<Vec<String>> {
    let segs: Vec<_> = command_risk::segments(cmd, Dialect::Posix).0.into_iter().filter(|s| !s.inner).collect();
    let mut end = segs.len();
    while end > 0 && segs[end - 1].words.first().is_some_and(|w| matches!(w.text.as_str(), "done" | "fi" | "esac")) {
        end -= 1;
    }
    while end > 0 {
        let from = (0..end).rev().find(|i| !segs[*i].piped)?;
        let words: Vec<String> = segs[end - 1].words.iter().map(|w| w.text.clone()).collect();
        let args = words.get(1..).unwrap_or(&[]);
        let short = |a: &String, letters: [char; 2]| a.starts_with('-') && !a.starts_with("--") && a.contains(letters);
        let stops = match words.first().map(|w| program(w)).unwrap_or_default().as_str() {
            "head" => true,
            "grep" | "egrep" | "fgrep" | "rg" => args.iter().any(|a| short(a, ['m', 'q']) || a.starts_with("--max-count") || a == "--quiet"),
            "sed" => args.iter().any(|a| !a.starts_with('-') && a.contains('q')),
            "awk" | "gawk" => args.iter().any(|a| a.contains("exit")),
            _ => false,
        };
        if stops && end - from > 1 {
            return Some(words);
        }
        if !segs[from].chained {
            return None;
        }
        end = from;
    }
    None
}

/// Who had read enough, when the program in front of the pipe ended only
/// because nobody read on: no failure, but it has not finished.
pub fn cut_off(cmd: &str, code: i32, dialect: Dialect, output: &str) -> Option<&'static str> {
    const NEXT: &str = "the next program in the pipe, as with | head,";
    // What Python and Node say about it. (With a name behind it the same
    // complaint of Python is about a file.)
    let complains = || {
        let last: Vec<&str> = output.lines().rev().map(str::trim).filter(|l| !l.is_empty()).take(4).collect();
        last.first().is_some_and(|l| matches!(*l, "OSError: [Errno 22] Invalid argument" | "BrokenPipeError: [Errno 32] Broken pipe")) || last.iter().any(|l| l.trim_end_matches(',') == "code: 'EPIPE'")
    };
    match (dialect, code) {
        (Dialect::Posix, 141) => Some(NEXT),
        // (Python says 120 for it when it writes at its end, else 1.)
        (Dialect::Posix, 120) if cmd.contains('|') => Some(NEXT),
        (Dialect::Posix, 1) if complains() && stops_early(cmd).is_some() => Some(NEXT),
        (Dialect::PowerShell, -1) if command_risk::cut_by_select(cmd).is_some() => Some("Select-Object -First"),
        _ => None,
    }
}

/// Whether `| head` may be all that a program failed of, but nobody can tell:
/// its complaint went into the same pipe (`python a.py 2>&1 | head -20`).
pub fn perhaps_cut_off(cmd: &str, code: i32, dialect: Dialect, output: &str) -> bool {
    if dialect != Dialect::Posix || code != 1 || !(cmd.contains("2>") || cmd.contains("|&")) {
        return false;
    }
    let Some(words) = stops_early(cmd).filter(|w| program(&w[0]) == "head") else { return false };
    let lines = |i: usize, a: &str| -> Option<usize> {
        match a.strip_prefix("--lines").map(|n| n.trim_start_matches('=')).or_else(|| a.strip_prefix("-n")) {
            Some("") => words.get(i + 1)?.parse().ok(),
            Some(n) => n.parse().ok(),
            None => a.strip_prefix('-')?.parse().ok(),
        }
    };
    let most = if words.len() == 1 { Some(10) } else { words.iter().enumerate().skip(1).find_map(|(i, a)| lines(i, a)) };
    most.is_some_and(|n| output.lines().count() >= n)
}

/// Exit codes that are an answer, not a failure. `output`: what the command
/// printed.
pub fn exit_meaning(cmd: &str, code: i32, dialect: Dialect, output: &str) -> Option<String> {
    use super::shell_pipes::only_looks;
    // Programs that pass on what they are given: behind them the one before
    // decides (`rg … | select -First 5`).
    // (Select-String ends with no code of its own, whatever it finds.)
    const FILTERS: &[&str] = &["head", "tail", "wc", "sort", "uniq", "cut", "tr", "less", "more", "cat", "tee", "nl", "column", "select-object", "sort-object", "measure-object", "out-string", "out-host", "tee-object", "select", "measure", "select-string", "sls"];
    // PowerShell could not read the command: nothing has run.
    if dialect == Dialect::PowerShell && output.contains("ParserError") {
        return None;
    }
    let all = command_risk::segments(cmd, dialect).0;
    let segs: Vec<&command_risk::Segment> = all.iter().filter(|s| !s.inner).collect();
    let words = |s: &command_risk::Segment| s.words.iter().map(|w| w.text.clone()).collect::<Vec<String>>();
    let name = |s: &command_risk::Segment| s.words.first().map(|w| program(&w.text)).unwrap_or_default();
    let mut n = segs.len().checked_sub(1)?;
    // `grep -q x a && echo yes` ends with grep's answer.
    while n > 0 && (dialect != Dialect::Posix && segs[n].piped && FILTERS.contains(&name(&segs[n]).as_str()) || segs[n].chained && matches!(name(&segs[n]).as_str(), "echo" | "printf" | "write-output" | "write-host")) {
        n -= 1;
    }
    let said = answer(segs[n], code, dialect, output);
    let begins = |n: usize| (0..=n).rev().find(|i| !segs[*i].piped).unwrap_or(0);
    let first = begins(n);
    let said = if dialect != Dialect::Posix || !segs[n].piped {
        said?.to_string()
    } else {
        // In Bash the code is that of the last one, or of a real program in front
        // of it that failed (`shell_pipes`).
        let real = segs[first..n].iter().find(|s| !only_looks(&words(s)));
        match (real, said) {
            (None, said) => said?.to_string(),
            (Some(r), None) if FILTERS.contains(&name(segs[n]).as_str()) => answer(r, code, dialect, output)?.to_string(),
            // Where something was printed, `grep` has found it.
            (Some(r), Some(said)) if output.trim().is_empty() => format!("{said}, unless {} itself ended with that code", name(r)),
            _ => return None,
        }
    };
    // robocopy shows itself that it has run, unless its header is hidden (`/NJH`,
    // `> log`): then the code may be its own, or that of what stands in front
    // (`tsc` ends with 2 when it has found errors, and npm passes that on).
    let copies = said.starts_with("robocopy");
    if copies && output.contains("ROBOCOPY     ::") {
        return Some(said);
    }
    static ERRORS_AWAY: LazyLock<Regex> = LazyLock::new(|| pattern(r"\s2>\s*(?:&1|\$null|/dev/null|nul)\b"));
    let low = ERRORS_AWAY.replace_all(&cmd.to_lowercase(), "").replace("||", "");
    // What a build says of itself when it has failed settles whose code it is.
    const FAILED: &[&str] = &["npm error", "npm ERR!", "ERR_PNPM", "error: ", "error[", "error Command failed", "error during build", "ERROR in "];
    let failed = output.lines().any(|l| FAILED.iter().any(|s| l.trim_start().starts_with(s)) || l.contains("error TS"));
    let hidden = copies && !failed && low.rfind("robocopy").is_some_and(|i| ["njh", "log:", "log+:", ">", "|"].iter().any(|h| low[i..].contains(h)));
    let perhaps = |who: &str| hidden.then(|| format!("{said}, unless {who} itself ended with that code"));
    // `cd web || exit 1; grep x a`
    let leaves = |s: &command_risk::Segment| {
        let words = words(s);
        let own = words.iter().position(|w| !matches!(w.as_str(), "then" | "else" | "do")).unwrap_or(0);
        words.get(own).is_some_and(|w| w == "exit") && words.get(own + 1).is_some_and(|c| *c == code.to_string())
    };
    if all.iter().any(leaves) {
        return perhaps("the program in front");
    }
    // What stands in front of `&&` ends the line with its own code when it fails
    // (`npm test && grep x log`), and then this one never ran. Under `set -e`
    // so does all that came before.
    let at_once = dialect == Dialect::Posix && segs.iter().any(|s| name(s) == "set" && s.words.iter().skip(1).any(|w| w.text == "errexit" || w.text.starts_with('-') && !w.text.starts_with("--") && w.text.contains('e')));
    // One that only looks or puts files in place says why it failed, or that it
    // found nothing. (A block, or `X=$(…)`, ends with the code of what is in it.)
    let harmless = |s: &command_risk::Segment| only_looks(&words(s)) || matches!(name(s).as_str(), "mkdir" | "cp" | "mv" | "rm" | "touch");
    let inside = |s: &command_risk::Segment| all.iter().filter(|o| o.within.iter().any(|(id, _)| s.blocks.contains(id))).all(harmless);
    let mut at = first;
    let mut or: Vec<&str> = Vec::new();
    while at > 0 && (segs[at].chained || at_once) {
        let end = at;
        at = begins(at - 1);
        for s in &segs[at..end] {
            let head = name(s);
            let complains = || output.lines().any(|l| l.starts_with(&format!("{head}: ")) || l.contains(&format!(": {head}: ")));
            if complains() {
                return None;
            }
            if !(head.is_empty() || harmless(s)) || !inside(s) {
                return perhaps(if head.is_empty() { "the program in front" } else { head.as_str() });
            }
            or.extend(answer(s, code, dialect, output).and_then(|a| a.strip_prefix(ONE_MEANS)).filter(|a| !said.contains(a)));
        }
    }
    or.dedup();
    Some(match said.strip_prefix(ONE_MEANS) {
        Some(what) if !or.is_empty() => format!("{ONE_MEANS}{}, or {what}", or.join(", or ")),
        _ => said,
    })
}

const ONE_MEANS: &str = "exit code 1 here means: ";

/// What an exit code of one command says, when it is no failure.
fn answer(seg: &command_risk::Segment, code: i32, dialect: Dialect, output: &str) -> Option<&'static str> {
    let head = seg.words.first().map(|w| program(&w.text)).unwrap_or_default();
    let second = seg.words.get(1).map(|w| w.text.to_lowercase()).unwrap_or_default();
    match (head.as_str(), code) {
        ("findstr", 1) if output.contains("FINDSTR: ") => None,
        ("findstr", 1) if seg.words.iter().skip(1).any(|w| !w.text.is_ascii()) => Some("findstr finds no letters with accents, so this says nothing about the files: use grep"),
        ("grep" | "rg" | "egrep" | "fgrep" | "findstr" | "ag" | "ack", 1) => Some("exit code 1 here means: nothing matched"),
        ("git", 1) if second == "grep" => Some("exit code 1 here means: nothing matched"),
        ("diff" | "fc" | "cmp", 1) => Some("exit code 1 here means: the files differ"),
        ("git", 1) if second == "diff" => Some("exit code 1 here means: there are differences"),
        ("test" | "[", 1) => Some("exit code 1 here means: the test is false"),
        ("where" | "which" | "command", 1) => Some("exit code 1 here means: not found"),
        ("robocopy", 0..=7) => Some("robocopy's codes 0 to 7 mean success"),
        // Not where it says that a path is not there, or that it was called wrongly.
        ("find", 1) if dialect == Dialect::Posix && output.lines().filter(|l| l.starts_with("find: ")).all(|l| l.contains("Permission denied") || l.contains("Access is denied")) => Some("find could not read some folders; the results above are valid"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn all() -> Shells {
        Shells { pwsh: None, bash: Some(PathBuf::from("bash.exe")) }
    }

    fn kind(c: &str) -> &'static str {
        match pick_from(c, None, &all()).unwrap().kind {
            ShellKind::Bash(_) => "bash",
            ShellKind::Cmd => "cmd",
            _ => "ps",
        }
    }

    #[test]
    fn a_line_that_begins_with_a_backslash_is_read() {
        assert_eq!(kind("\\\nls -la"), "bash");
        assert_eq!(kind("\\"), "bash");
    }

    /// Words of Windows that Bash or its programs would take for something else.
    #[test]
    fn what_windows_means_reaches_the_right_program() {
        for (cmd, runs) in [
            ("fc a.csv b.csv", "fc.exe a.csv b.csv"),
            ("mkdir a\\b\\c && echo ok", "mkdir -p a/b/c && echo ok"),
            ("mkdir a/b", "mkdir a/b"),
            ("mkdir -p a\\b", "mkdir -p a/b"),
            ("mkdir a b", "mkdir a b"),
            ("findstr /n \"Áo\" a.csv", "grep -F -n -e 'Áo' a.csv"),
            ("findstr /i /c:\"Áo thun\" data\\a.csv", "grep -F -i -e 'Áo thun' data/a.csv"),
            ("findstr \"Áo quần\" a.csv", "grep -F -e 'Áo' -e 'quần' a.csv"),
            ("type a.csv | findstr \"Áo\"", "cat a.csv | grep -F -e 'Áo'"),
            ("type \"ghi chú.txt\" | head -3", "cat \"ghi chú.txt\" | head -3"),
        ] {
            let p = pick_from(cmd, None, &all()).unwrap();
            assert!(matches!(p.kind, ShellKind::Bash(_)), "{cmd}");
            assert_eq!(p.command, runs, "{cmd}");
            assert_eq!(as_run(&p.command, Dialect::Posix), p.command, "{cmd}: once is enough");
        }
        // Without an accent, or with a pattern, findstr is what is meant.
        for c in ["findstr /n \"Ao\" a.csv", "findstr /s /i \"Áo\" *.csv", "findstr /r \"Á.*o\" a.csv", "findstr \"Á.o\" a.csv"] {
            assert!(pick_from(c, None, &all()).unwrap().command.contains("findstr"), "{c}");
        }
        assert_eq!(kind("type a.csv | findstr Ao"), "ps");
    }

    #[test]
    fn git_bash_runs_everything_that_is_not_clearly_for_windows() {
        for c in [
            "cat <<'EOF' > a.py\nprint(1)\nEOF", "ls -la | head -20", "export FOO=1; env", "rm -rf node_modules", "cargo build && cargo test", "npm test 2>&1 | tail -50", "for f in *.rs; do echo $f; done", "grep -rn TODO src | wc -l", "FOO=bar npm test",
            "which python", "touch a && echo ok", "find . -name '*.py' | xargs wc -l", "curl -s https://a.b/c | jq .x", "if [ -f a ]; then cat a; fi", "mkdir -p a/b && cd a/b && git init",
            // Neutral commands, which 5.1 used to get.
            "cargo test", "cargo build 2>&1", "git status", "npm run build", "echo hi", "dotnet build", "cat README.md", "curl -s http://localhost:3000/api", "curl -X POST -H \"Content-Type: application/json\" -d '{\"a\":1}' http://localhost:1/x", "python -c \"print(\\\"hi\\\")\"",
            "node -e 'console.log(\"x\")'", "python app.py > log 2>&1 &", "rm check.mjs; ls", "sc query eventlog", "type python", "ls -la; dir", "rm -rf a; copy b c", "find . -name '*.log' -and -size +1M", "docker ps -f name=x",
            // PowerShell's words inside heredocs, quotes and other scripts.
            "cat <<'EOF' > README.md\nRun `npm install`, then Get-ChildItem $env:TEMP.\nEOF", "cat > a.php <<'EOF'\n<?php echo $_GET['x']; if ($a -eq 1) {}\nEOF", "python - <<PY\nprint(1)\nPY", "cat > run.ps1 <<EOF\n$x = @{ a = 1 }\nEOF", "git commit -m 'use Get-Content and $_ here'",
            "grep -rn 'Get-ChildItem' .", "node -e '\nconst r = await fetch(\"http://localhost:3499/api/items\" + q);\nif (r.ok) { console.log(`n`) }'", "cd \"C:/x y\" && python -c \"print(1)\" && cat -A mayin.ini",
            "if [ \"$i\" -eq 1 ]; then echo a; fi", "npm test; [ $? -ne 0 ] && echo bad", "[[ $a == b ]] && echo x", "while read l; do echo \"$l\"; done < a", "git stash show stash@{0} | head", "git log HEAD@{1}", "echo \"built `date`\"", "echo \"$(basename \"$PWD\") ok\"",
            "docker run --rm \\\n  -v x:/y \\\n  image", "npm test 2>$null | head -5", "ls 2>$null", "grep -rnE \"class\\s+Foo\" src | head -20", "rg \"\\bfoo\\b\" | wc -l", "case $1 in start) echo x;; esac", "echo $((1 + 2))", "npm run start-server", "test -f a -and -f b", "foo() { echo $1; }; foo a", "date +%Y%m%d", "git log --format=%cd%n",
            "powershell -NoProfile -File build/x.ps1", "cd web && powershell -NoProfile -Command \"Get-Date\"", "set -e; FOO=1 make",
            // Bash's own, though PowerShell has the same signs for something else.
            "git log --oneline @{u}..HEAD", "git log @{upstream}..", "git diff --stat @{1}", "git rev-parse --abbrev-ref '@{u}'", "ls nothere |& tee out.log", "make |& tee build.log", "mkdir -p newdir && cd $_ && echo x > here.txt", "npm test 2>/dev/null; echo \"exit: $LASTEXITCODE\"",
            // Windows' find, findstr and xcopy, and the environments of Python.
            "tasklist | find \"explorer.exe\"", "netstat -ano | find \":135\"", "find /c /v \"\" a.txt", "findstr /s /i \"TODO\" src\\*.js", "xcopy src\\* dest\\ /E /I /Y", ".venv\\Scripts\\activate && pip list",
        ] {
            assert_eq!(kind(c), "bash", "{c}");
        }
        for c in [
            "Get-ChildItem -Recurse | Select-Object -First 5", "$env:PATH", "Get-Content a.txt | Select-String foo", "$x = 5; $x + 1", "Test-Path a && Write-Output b", "if (Test-Path a) { 'x' }", "New-Item -ItemType Directory foo", "while ($true) { break }", ".\\run.ps1 -Name x",
            "dir", "dir | findstr x", "ls *.log | rm", "del a.txt", "copy a b", "move a b; ls", "Get-Process", "get-process", "start-sleep 1", "ls -Recurse -Filter *.rs", "rm -Recurse -Force build", "mkdir -Force a", "cat a.txt -Tail 5", "if ($a -eq 1) { 'x' }", "foreach ($f in ls) { $f.Name }", "npm list | where { $_ -match 'x' }",
            "& \"C:\\Program Files\\x\\a.exe\" b", "echo \"$env:USERPROFILE\"", "[math]::Round(1.5)", "[Console]::Out", "$a.Count", "(ls).Count", "cargo build 2>&1 | select -First 5", "@('a','b') -join ','", "@'\nit's\n'@ | Set-Content a.txt", "echo \"a`nb\"", "type notes.txt", "type \"ghi chú.txt\"", ".\\gradlew test", "try { x } catch { y }",
            "Get-Content a.txt -Raw # it's here", "cd src; Get-ChildItem", "npm install `\n  --save x", "echo \"$((Get-Date).Year)\"", "ConvertTo-Html -Head x", "'a','b' | ForEach-Object { $_ }",
            "$h = @{}", "@{ a = 1 }", "@{'a b'=1}", "$h=@{a=1;b=2}", "x | & 'a b.exe'", "dir | % { $_ }", "python fail.py; echo \"exit: $LASTEXITCODE\"", "npm test; exit $LASTEXITCODE",
        ] {
            assert_eq!(kind(c), "ps", "{c}");
        }
        for c in ["dir /b /s *.rs", "if exist a.txt del a.txt", "cd x && rd /s /q build", "set FOO=1 && node a.js", "echo %USERPROFILE%", "date /t", "type \"%APPDATA%\\x.txt\"", "for %f in (*.txt) do echo %f", "copy /Y a b"] {
            assert_eq!(kind(c), "cmd", "{c}");
        }
    }

    #[test]
    fn without_git_bash_powershell_runs_it() {
        let none = Shells::default();
        for c in ["cargo test", "curl -s http://localhost:3000", "cat README.md", "ls | head", "cat <<'EOF' > a\nx\nEOF", "git status"] {
            assert_eq!(pick_from(c, None, &none).unwrap().kind, ShellKind::PowerShell, "{c}");
        }
        let p = pick_from("a && b", None, &none).unwrap();
        assert!(p.kind == ShellKind::PowerShell && p.command.contains("if($__t){ "));
        assert_eq!((p.note, pick_from("a", Some("ps"), &none).unwrap().note), (Some("Windows PowerShell 5.1"), None));
        assert!(pick_from("ls", Some("bash"), &none).unwrap_err().contains("not installed"));
        assert!(pick_from("ls", Some("fish"), &all()).is_err());
    }

    #[test]
    fn cmd_gets_its_own_separator() {
        assert_eq!(run("del /q *.log; echo \"a; b\""), "del /q *.log & echo \"a; b\"");
        assert_eq!(run("set PATH=C:\\x;%PATH% && tool"), "set PATH=C:\\x;%PATH% && tool");
    }

    fn run(c: &str) -> String {
        pick_from(c, None, &all()).unwrap().command
    }

    #[test]
    fn windows_paths_reach_bash_in_one_piece() {
        for (c, want) in [
            (r"cd C:\Users\PC\app && npm test 2>&1 | tail -40", "cd C:/Users/PC/app && npm test 2>&1 | tail -40"),
            (r"python C:\Users\PC\a.py", "python C:/Users/PC/a.py"),
            (r"python C:\\Users\\PC\\a.py --out=D:\x\y.txt", "python C:/Users/PC/a.py --out=D:/x/y.txt"),
            (r"node src\main.js; python tests\run_all.py ..\lib\a.py", "node src/main.js; python tests/run_all.py ../lib/a.py"),
            ("cd \"C:\\Program Files\\\" && ls | head", "cd \"C:/Program Files/\" && ls | head"),
            (r#"ls "$HOME"\Downloads \\nas\share\x | head"#, r#"ls "$HOME"/Downloads //nas/share/x | head"#),
            (r"cat C:\Users\ && ls", "cat C:/Users/ && ls"),
            (r".\gradlew.bat test 2>&1 | tail -5", "./gradlew.bat test 2>&1 | tail -5"),
            (r"cd /d D:\work && npm test", "cd D:/work && npm test"),
            (r".venv\Scripts\python.exe -m pytest -q; git add src\a.rs", ".venv/Scripts/python.exe -m pytest -q; git add src/a.rs"),
            (r"python -m pytest tests\test_a.py::test_b -q", "python -m pytest tests/test_a.py::test_b -q"),
            (r"rm -rf dist && mkdir -p dist && copy index.html dist\", "rm -rf dist && mkdir -p dist && cp index.html dist/"),
            ("touch a.txt; type a.txt", "touch a.txt; cat a.txt"),
            (r"cp -r src\* dest\ && ls a\", "cp -r src/* dest/ && ls a/"),
            (r"rg -n foo\.bar src\lib", r"rg -n foo\.bar src/lib"),
            ("echo hi > nul 2>NUL; ls -l 2>$null", "echo hi > /dev/null 2>/dev/null; ls -l 2>/dev/null"),
        ] {
            assert_eq!(run(c), want, "{c}");
            assert_eq!(as_run(want, Dialect::Posix), want, "twice changes nothing");
        }
        // Escapes, patterns, quoted text and heredocs stay as they are.
        for c in [
            r"grep -rn foo\.bar src | head", r"find . -name \*.py -exec rm {} \; | wc -l", r"cat My\ File.txt | tail -1", "grep -n 'C:\\a\\b' x", r#"python -c "print('C:\\a')" | cat"#, r"sed s/\\d/x/ a", r"ls /c/Program\ Files", "cat > a.bat <<'EOF'\ndir C:\\a\\b > nul\nEOF",
            "git grep foo\\.bar", "curl -d '{\"p\":\"C:\\\\a\\\\\"}' x", r"rm foo\*", r"cat My\ Dir/a\ b", "rg \"C:\\\\Users\" .", r"printf a\\nb",
        ] {
            assert_eq!(run(c), c);
        }
        assert_eq!(run("copy a b >nul 2>$null; 'x > nul '"), "copy a b >$null 2>$null; 'x > nul '");
        assert_eq!(as_run("rd /s/q x; irm https://a.b/c/Users", Dialect::PowerShell), "rd /s/q x; irm https://a.b/c/Users");
    }

    /// The command with its pipes as they are run.
    fn whole(c: &str) -> String {
        crate::tools::shell_pipes::keep_codes(&run(c)).1.into_owned()
    }

    /// It goes into a file, and may be a script with here-documents, pipes and
    /// commands of Windows of its own.
    #[test]
    fn the_text_of_a_here_document_stays_as_it_was_sent() {
        const PIPE: &str = "{ npm t | tail -1; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }";
        let inner = "  cat > .env <<EOF\n  A=1\n  EOF\n  npm run build 2>&1 | tee build.log\n  copy C:\\x\\y.txt D:\\z && type a.txt > nul \\\n  | find \"x\"\n";
        for (word, end) in [("'EOF'", "EOF"), ("\"EOF\"", "EOF"), ("\\EOF", "EOF"), ("EOF", "EOF"), ("'END OF IT'", "END OF IT")] {
            let c = format!("mkdir -p a && cat > a/deploy.yml <<{word}\n{inner}{end}\n");
            assert_eq!(whole(&c), c);
            // Behind it are commands again.
            assert_eq!(whole(&format!("{c}npm t | tail -1; del a.txt")), format!("{c}{PIPE}; rm a.txt"));
        }
        let tabs = "cat > a.sh <<-'EOF'\n\tif true; then\n\t\tnpm t | tail -1\n\tfi\n\t EOF\n\tEOF\n";
        assert_eq!(whole(&format!("{tabs}npm t | tail -1")), format!("{tabs}{PIPE}"));
        let inside = "x=$(cat <<EOF\nnpm t | tail -1\nEOF)\n";
        assert_eq!(whole(&format!("{inside}npm t | tail -1")), format!("{inside}{PIPE}"));
        for c in ["cat > a.txt <<-\\EOF\n\tnpm t | tail -1\n\tEOF\nnpm t", "cat > a.txt << E\\OF\nnpm t | tail -1\nEOF\nnpm t"] {
            assert_eq!(whole(c), c, "its word is no path");
        }
        // Without a proper end Bash takes all that is left for its text.
        for c in ["cat > a.txt <<EOF\nnpm t | tail -1\n  EOF\nnpm t | tail -1; del a.txt", "cat > a.txt <<'EOF'\nnpm t | tail -1; del a.txt \\\n  b.txt"] {
            assert_eq!(whole(c), c);
        }
        // These signs move bits.
        assert_eq!(run("echo $((1 << 2)) ${a[1 << 1]}\ndel a.txt | head -1\n2"), "echo $((1 << 2)) ${a[1 << 1]}\nrm a.txt | head -1\n2");
    }

    /// Bash sees no line break behind a backslash, whatever stands in front.
    #[test]
    fn a_backslash_joins_two_lines_where_bash_does_it() {
        for (c, want) in [
            ("python x.py 2>&1 |\\\ntail -1", "python x.py 2>&1 |tail -1"),
            ("node a.js --ten=ao\\\n  --gia=1 | tail -1", "node a.js --ten=ao  --gia=1 | tail -1"),
            ("cd web &&\\\nnpm test", "cd web &&npm test"),
            ("node a.js \\\r\n  --port 1 \\\r\n  --host x | head", "node a.js   --port 1   --host x | head"),
            ("echo \"a\\\nb\" 'c\\\nd' a\\\\\n# e\\\nls | head", "echo \"ab\" 'c\\\nd' a\\\\\n# e\\\nls | head"),
            ("cat <<'EOF'\na \\\nb\nEOF\nls \\\n  -la", "cat <<'EOF'\na \\\nb\nEOF\nls   -la"),
            ("\\\nls -la", "ls -la"),
            // A path of Windows ends there, and with it the line.
            ("cd C:\\Users\\PC\\\nnpm test | head -3", "cd C:/Users/PC/\nnpm test | head -3"),
            ("rm -rf dist && mkdir dist\ncopy a.html dist\\\nls dist", "rm -rf dist && mkdir dist\ncp a.html dist/\nls dist"),
            ("cp a.html dist\\\n  && ls | head", "cp a.html dist  && ls | head"),
        ] {
            assert_eq!(run(c), want, "{c}");
            assert_eq!(as_run(want, Dialect::Posix), want, "twice changes nothing");
        }
        // To PowerShell it is a part of the name.
        assert_eq!(kind("cd src\\\nGet-Content a.txt"), "ps");
    }

    #[test]
    fn what_bash_itself_means_is_left_to_it() {
        for c in [
            // Whether there is such a program.
            "type node >/dev/null 2>&1 && echo 'đã có Node' || echo 'chưa cài Node'", "if ! type python >/dev/null 2>&1; then echo no; fi", "type git &>/dev/null", "type node>/dev/null", "type python3.11 > /dev/null 2>&1", "type npm.cmd >/dev/null 2>&1 && echo x", "type -p a.sh | head -1", "type ./gradlew | head -1", "type node.exe | head -1",
            "type node_modules/.bin/tsc >/dev/null 2>&1 && echo x", "type ../run | head -1", "type /usr/bin/node | head -1",
            // Words and functions of the script.
            "case $1 in start) npm start;; copy) cp a b;; copy|move) mv a b;; esac", "copy() { cp -v \"$1\" \"$2\"; }; copy a.txt b.txt | head", "function del { rm -i \"$@\"; }; del a.txt | head", "alias move='mv -i'; move a b | head",
            // It looks for files, not for words.
            "echo a | find src", "ls | find web -name x",
        ] {
            assert_eq!(run(c), c);
        }
        for (c, want) in [
            ("type src\\a.txt >/dev/null 2>&1 && echo x", "cat src/a.txt >/dev/null 2>&1 && echo x"),
            ("touch x; type build.bat", "touch x; cat build.bat"),
            ("type .env.example > .env; ls -la", "cat .env.example > .env; ls -la"),
            ("ls -la; type src/Makefile", "ls -la; cat src/Makefile"),
            ("type .git/HEAD | head -1", "cat .git/HEAD | head -1"),
        ] {
            assert_eq!(run(c), want);
        }
        assert_eq!(kind("type scripts/deploy"), "ps");
    }

    #[cfg(windows)]
    fn ps(c: &str) -> String {
        as_run(c, Dialect::PowerShell).into_owned()
    }

    /// `/c/Users` is a folder only where a command is told a path; `/p/ao-thun`
    /// is a page of a shop.
    #[cfg(windows)]
    #[test]
    fn text_for_powershell_stays_as_it_was_written() {
        for c in [
            r#"(Get-Content index.html -Raw) -replace 'href="/san-pham/ao"','href="/p/ao-thun"' | Set-Content index.html"#,
            "@'\n<a href=\"/c/ao-nam\">it's</a> > nul\n'@ | Set-Content menu.html", "@\"\n<a href=\"/c/Users\">$x</a>\n\"@ | Out-File a.html", "Set-Content duong-dan.txt \"/p/ao-thun\"",
            // Also where there is such a folder.
            "Set-Content a.txt '/c/Users'", "Add-Content -Path a.txt -Value \"/c/Users\", '/c/Windows'", "'x' | Out-File a.txt -InputObject '/c/Users'", "echo /c/Users", "Write-Output '/c/Users' | Out-File a.txt", "$x -replace '/home','/c/Users'", "('a' -replace 'a', '/c/Users')", "'{0}' -f '/c/Users'",
            "'/c/Users' -split '/c/Users' -join '/c/Users'", "if ((Get-Item a).FullName -like '/c/Users') { 'x' }", "ls | Where-Object FullName -like '/c/Users'", "Select-String '/c/Users' a.txt", "Write-Output \"xem /c/Users/PC\"", "git commit -m 'sửa /c/Users/PC'", "[IO.File]::WriteAllText($p, '/c/Users')", "[IO.File]::AppendAllText($p,'/c/Users')", "# ls /c/Users",
            "'/c/Users', '/c/Windows' | Set-Content a.txt", "'/c/Users' > a.txt", "(Get-Content a.txt).Replace('/c/Users','x') | Set-Content a.txt", "if ($x -in '/c/Users') { 'x' }", "$t = '<a href=\"/c/Users\">x</a>'; Set-Content a.html $t", "@{ url = '/c/Users' } | ConvertTo-Json | Set-Content a.json", "Set-Content (Join-Path dist '/c/Users') '/c/Users'",
            // No such folder: a page of the shop.
            "$f = 'a.html'; $url = '/c/khong-co'; (Get-Content $f) -replace '#', $url | Set-Content $f", "$url='/c/khong-co'; Add-Content a.txt $url", "$f = $root + '/c/khong-co/a.html'; Set-Content $f $x", "foreach ($r in '/c/khong-co','/p/x') { $o = 'dist' + $r; mkdir $o }; mkdir (Join-Path dist $r)", "$r = '/c/khong-co'; $o = 'dist'; $o += $r; mkdir $o; ls \"dist$r\"",
            "foreach ($r in '/c/khong-co','/p/x') { curl.exe \"http://localhost$r\" }", "node a.js /c/khong-co --path=/c/khong-co", "curl.exe /p/ao-thun", "cmd /c/khong-co", "Get-Item 'it",
        ] {
            assert_eq!(ps(c), c);
        }
        for (c, want) in [
            ("Get-Content /c/Users/a.txt", "Get-Content C:/Users/a.txt"),
            ("Get-Item /c/Users/PC, '/c/Users/ab c'", "Get-Item C:/Users/PC, 'C:/Users/ab c'"),
            ("cd \"/c/Program Files/x\"; npm test", "cd \"C:/Program Files/x\"; npm test"),
            ("$t = Get-Content '/c/Users/a.txt' -Raw", "$t = Get-Content 'C:/Users/a.txt' -Raw"),
            ("foreach ($f in ls /c/Users) { $f.Name }", "foreach ($f in ls C:/Users) { $f.Name }"),
            ("& '/c/Windows/notepad.exe' a.txt; /c/Windows/System32/whoami.exe /all", "& 'C:/Windows/notepad.exe' a.txt; C:/Windows/System32/whoami.exe /all"),
            ("python /c/Users/a.py --out /c/Users/b; git -C /c/Users/app status", "python C:/Users/a.py --out C:/Users/b; git -C C:/Users/app status"),
            ("Set-Content -NoNewline /c/Users/a.txt '/c/Users'", "Set-Content -NoNewline C:/Users/a.txt '/c/Users'"),
            ("(Get-Content /c/Users/a.html) -replace '/c/Users', '/c/Windows' | Set-Content -Path /c/Users/b.html", "(Get-Content C:/Users/a.html) -replace '/c/Users', '/c/Windows' | Set-Content -Path C:/Users/b.html"),
            ("Select-String -Path /c/Users/*.log -Pattern '/c/Users'; rg '/c/Users' /c/Users/x", "Select-String -Path C:/Users/*.log -Pattern '/c/Users'; rg '/c/Users' C:/Users/x"),
            ("echo '/c/Users' 2>nul > /c/Users/a.txt", "echo '/c/Users' 2>$null > C:/Users/a.txt"),
        ] {
            assert_eq!(ps(c), want);
            assert_eq!(ps(want), want, "twice changes nothing");
        }
    }

    /// Turned by half it would empty the folder it runs in, or move many files
    /// onto one.
    #[cfg(windows)]
    #[test]
    fn a_line_for_powershell_works_in_one_place() {
        for c in [
            "if (Test-Path '/c/Users/a') { Set-Location '/c/Users/a'; Remove-Item * -Recurse -Force }", "if(-not (Test-Path /c/Users/a)){mkdir /c/Users/a}; ls *.jpg | %{Move-Item $_ /c/Users/a}", "$d = '/c/Users/a'; New-Item -ItemType Directory -Force $d; Copy-Item b.xlsx /c/Users/a",
            "[string]$d=\"/c/Users/a\"; cd $d", "foreach ($f in '/c/Users/a','/c/Users/b') { rm $f }; @('/c/Users/a', '/c/Users/b') | % { ls $_ }", "try { cp a /c/Users/b } catch { $_ }; function Go($p = '/c/Users/a') { cd $p; return '/c/Users/b' }", "Copy-Item (ls *.jpg) '/c/Users/a'; $x = if ($y) { '/c/Users/a' } else { '/c/Users/b' }",
            "$h = [IO.File]::ReadAllText('/c/Users/a.html'); [IO.File]::WriteAllText('/c/Users/a.html',$h)", "node a.js --out=/c/Users/a \"--in=/c/Users/a b\" -x '/c/Users/b'; ls /c/Users/a", "$env:PATH += ';/c/Users/a'; $env:PATH = $env:PATH + \";/c/Users/a/bin\"; \"$((ls '/c/Users/a').Count) file\"", "$p = @{ Path = '/c/Users/a'; Force = $true }; New-Item @p",
            "Start-Process powershell -ArgumentList '-Command','cd /c/Users/a; npm t'; Start-Process ffmpeg -ArgumentList \"-i /c/Users/a.mp4 `\"/c/Users/b c.mp4`\"\"", "$x = powershell -Command \"ls '/c/Users/a b'\"; $y = python -c \"print(open('/c/Users/a').read())\"",
            // A folder that is still to be made: only the drive is there.
            "New-Item -ItemType Directory -Force /c/khong-co/web; cd /c/khong-co/web; Remove-Item *; node a.js /c/khong-co/web", "Copy-Item a -Destination /c/khong-co -Recurse; Get-Item /c/khong-co/a", "Expand-Archive a.zip /c/khong-co; node a.js > /c/khong-co.txt; ls | Out-File \"/c/khong-co-$x.txt\"; Copy-Item a /c/",
            "$d='/c/khong-co'; if (-not (Test-Path $d)) { mkdir $d }; Copy-Item *.xlsx $d", "$to = '/c/khong-co'; $d = \"$to/$(Get-Date -Format yyyy)\"; ni $d -ItemType Directory", "foreach ($d in '/c/khong-co','/c/khong-co-2') { New-Item -ItemType Directory (Join-Path $d a) }",
        ] {
            let want = c.replace("/c/", "C:/");
            assert_eq!(ps(c), want);
            assert_eq!(ps(&want), want, "twice changes nothing");
        }
    }

    /// What stands in brackets is what the word it belongs to is.
    #[cfg(windows)]
    #[test]
    fn brackets_behind_a_command_of_powershell_are_read_as_its_words() {
        for c in [
            "New-Item -ItemType Directory -Force ('/c/khong-co/' + $n)", "Copy-Item a.xlsx ('/c/khong-co/' + (Get-Date -Format yyyyMMdd) + '.xlsx')", "Set-Location('/c/khong-co')", "Get-Content @('/c/khong-co/a.txt','/c/khong-co/b.txt') | Set-Content c.txt", "'x' | Out-File ('/c/khong-co' + '.txt')",
            "Start-Process powershell -ArgumentList @('-NoExit','-Command','cd /c/Users/a; npm run dev')", "$p = @{ Path = '/c/khong-co'; ItemType = 'Directory' }; New-Item @p", "$t = @{ Path = 'a'; Destination = ('/c/khong-co/' + $n) }; Copy-Item @t", "$d = if ($a) { '/c/khong-co' } else { '/c/khong-co-2' }; mkdir $d",
            "'/c/khong-co','/c/khong-co-2' | % { New-Item -ItemType Directory -Force $_ }", "@('/c/khong-co', '/c/khong-co-2') | ForEach-Object { if (-not (Test-Path $_)) { mkdir $_ } }", "New-Item -Force ('/c/khong-co/{0:yyyy}' -f (Get-Date))", "$goc = '/c/khong-co'; mkdir ($goc + '/2026')", "[IO.File]::WriteAllText(('/c/khong-co/' + $x), $t)",
            "if (!(Test-Path('/c/khong-co'))) { mkdir('/c/khong-co') }",
            // The text is what comes out of the pipe.
            "Set-Content all.txt ('/c/khong-co/a.txt','/c/khong-co/b.txt' | % { Get-Content $_ })", "(@('/c/khong-co/a.txt','/c/khong-co/b.txt') | % { Get-Content $_ }) | Set-Content all.txt", "Write-Host ('/c/Users/a.txt' | Get-Item).Length",
        ] {
            let want = c.replace("/c/", "C:/");
            assert_eq!(ps(c), want);
            assert_eq!(ps(&want), want, "twice changes nothing");
        }
        for c in [
            "Write-Host ('/c/Users/x')", "Write-Host('/c/Users/x')", "Set-Content a.txt ('/c/Users' + $n)", "Set-Content a.txt @('/c/Users/a','/c/Users/b')", "Add-Content -Path a.txt -Value (@('/c/Users/a','b') -join ',')", "[IO.File]::WriteAllText($p, ('/c/Users/a' + $x))", "'/c/Users/a', (Get-Date) | Set-Content a.txt",
            "\"/c/Users/a $(Get-Date)\" | Set-Content a.txt", "if ($r -in ('/c/Users','/c/Windows')) { 'x' }", "if (('/c/Users/' + $y) -eq $z) { 'x' }", "Test-Path ('dist' + ('/c/Users' + $x))", "Join-Path dist ('/c/Users' + $x)", "$p = $p -replace '/c/Users/a','b'; Remove-Item $p",
            "Set-Content a.txt ('/c/Users/a','/c/Users/b' | Set-Content b.txt)", "Set-Content a.txt ('/c/khong-co','/c/ao' | % { \"dist$_\" })",
            // Pages of a shop.
            "'/c/khong-co','/c/ao' | % { New-Item -ItemType Directory -Force \"dist$_\" }", "'/c/khong-co','/c/ao' | % { Get-ChildItem *.tmp | % { Remove-Item $_ } }", "$p = @{ url = '/c/khong-co'; Path = 'a' }; New-Item @p", "$body = @{ path = '/c/khong-co' } | ConvertTo-Json; Invoke-RestMethod http://a.b -Method Post -Body $body",
            "foreach ($r in @('/c/khong-co','/c/ao')) { $o = 'dist' + $r; mkdir $o }", "Start-Process node -ArgumentList @('seed.js','/c/khong-co')", "$d = if ($a) { '/c/khong-co' } else { '/c/ao' }; Set-Content a.txt $d", "$map = @{ '/c/khong-co' = 'x' }; $map",
        ] {
            assert_eq!(ps(c), c);
        }
    }

    #[test]
    fn words_behind_a_command_inside_a_word_are_its_neighbours() {
        let said = |c: &str| {
            let code = Lexed::new(c).code(false);
            let of = |p: &Part| p.words.iter().map(|w| Lexed::new(c).slice(w)).collect::<Vec<_>>().join("|");
            parts(&code).iter().map(|p| format!("{}{}{}", if p.piped { "|" } else { "" }, if p.inner.is_some() { "^" } else { "" }, of(p))).collect::<Vec<_>>()
        };
        assert_eq!(said("docker run -v \"$(pwd)\":/app -w /app x"), ["docker|run|-v|\"$(pwd)\":/app|-w|/app|x", "^pwd"]);
        assert_eq!(said("a --x=$(b c; d) e | f <(g h) i"), ["a|--x=$(b c; d)|e", "^b|c", "^d", "|f|<(g h)|i", "^g|h"]);
        assert_eq!(said("for f in $(ls *.js) copy; do echo $f; done"), ["for|f|in|$(ls *.js)|copy", "^ls|*.js", "echo|$f", "done"]);
        assert_eq!(said("(cd a && b) |& c; X=$(d) e 2>&1 &> f"), ["cd|a", "b", "|c", "^d", "e|2>&1|&>|f"]);
        for c in ["for f in $(ls *.js) copy; do echo $f; done", "python args.py $(echo a) tree", "echo $((1 + (2 * 3))) dir"] {
            assert_eq!(run(c), c);
        }
        assert_eq!(run("echo $(type a.txt) type; del x.txt | head -1"), "echo $(cat a.txt) type; rm x.txt | head -1");
    }

    #[test]
    fn an_environment_of_python_is_opened_in_the_shell_itself() {
        for (c, want) in [
            (r".venv\Scripts\activate && python where.py", "source .venv/Scripts/activate && python where.py"),
            (".venv/Scripts/activate\npip install -r requirements.txt", "source .venv/Scripts/activate\npip install -r requirements.txt"),
            (r"cd web && venv\Scripts\activate.bat && pip list", "cd web && source venv/Scripts/activate && pip list"),
            (r"call venv\Scripts\activate.bat & python x.py", "source venv/Scripts/activate ; python x.py"),
            ("source venv/Scripts/activate.bat; python x.py", "source venv/Scripts/activate; python x.py"),
            (r#""C:\my app\.venv\Scripts\Activate.ps1" && python x.py"#, "source \"C:/my app/.venv/Scripts/Activate\" && python x.py"),
            (r"C:\Users\PC\miniconda3\Scripts\activate base && conda list", "source C:/Users/PC/miniconda3/Scripts/activate base && conda list"),
        ] {
            assert_eq!(run(c), want, "{c}");
            assert_eq!(as_run(want, Dialect::Posix), want, "twice changes nothing");
        }
        for c in ["source .venv/Scripts/activate && python x.py", ". .venv/Scripts/activate", "ls .venv/Scripts/activate", "npm run activate", "./activate && ls", "cat > a.sh <<'EOF'\n.venv\\Scripts\\activate\nEOF"] {
            assert_eq!(as_run(c, Dialect::Posix), c);
        }
    }

    #[test]
    fn windows_own_find_looks_for_text() {
        for (c, want) in [
            ("tasklist | find \"explorer.exe\"", "tasklist | grep -F \"explorer.exe\""),
            ("tasklist | find /i /c \"node\" && echo up", "tasklist | grep -F -i -c \"node\" && echo up"),
            ("find /n \"-x\" a.txt", "grep -F -n -e \"-x\" a.txt"),
            ("find /c /v \"\" a.txt", "grep -F -c  \"\" a.txt"),
            ("type a.txt | find \"\"", "cat a.txt | grep -F -v \"\""),
            ("git log | FIND.EXE \"fix\" | wc -l", "git log | grep -F \"fix\" | wc -l"),
        ] {
            assert_eq!(run(c), want, "{c}");
            assert_eq!(as_run(want, Dialect::Posix), want, "twice changes nothing");
        }
        // Bash's own looks for files.
        for c in ["find . -name '*.py' | xargs wc -l", "find \"$DIR\" -name x", "find \"my dir\" -type f", "find src | head", "find \"my dir\"", "ls | xargs find", "find /c/Users/PC -maxdepth 1", "echo a | find . -newer b", "find"] {
            assert_eq!(run(c), c);
        }
        // Without Git Bash cmd.exe has it: PowerShell would take the quotes away.
        let p = pick_from("tasklist | find \"node\"", None, &Shells::default()).unwrap();
        assert_eq!((p.kind, p.command.as_str()), (ShellKind::Cmd, "tasklist | find \"node\""));
    }

    #[test]
    fn a_script_for_powershell_is_quoted_once() {
        for (c, want) in [
            (r#"powershell -NoProfile -Command "Add-Type -A x; \$z=[IO.Compression.ZipFile]::OpenRead((Resolve-Path anh.zip)); 'entries: ' + \$z.Entries.Count""#, "Add-Type -A x; $z=[IO.Compression.ZipFile]::OpenRead((Resolve-Path anh.zip)); 'entries: ' + $z.Entries.Count"),
            (r#"powershell.exe -ExecutionPolicy Bypass -c 'Get-Content "a b.txt"' 2>&1"#, "Get-Content \"a b.txt\""),
            (r#"powershell -Command "Write-Output \"a b\" 'C:\\x\y'""#, r#"Write-Output "a b" 'C:\x\y'"#),
            (r#"powershell -Command "Write-Output `"a $x`"""#, "Write-Output \"a $x\""),
            (r#"powershell -Command "Write-Output ""a b"" ""#, "Write-Output \"a b\" "),
            (r#"powershell "Get-Item '\\nas\share'""#, r"Get-Item '\\nas\share'"),
            ("powershell -c 'it'\\''s'", "it's"),
            ("powershell -Command Get-ChildItem -Recurse", "Get-ChildItem -Recurse"),
            ("powershell -Command \"Get-Item /c/Users/PC\"", "Get-Item C:/Users/PC"),
        ] {
            let p = pick_from(c, None, &Shells { pwsh: Some("pwsh.exe".into()), ..all() }).unwrap();
            assert_eq!((p.kind, p.command.as_str()), (ShellKind::PowerShell, want), "{c}");
            assert_eq!(as_run(c, Dialect::PowerShell), want, "and that is what is judged");
        }
        assert_eq!(pick_from("pwsh -c 'Get-Date'", None, &all()).unwrap().kind, ShellKind::PowerShell);
        for c in ["powershell", "powershell -File a.ps1", "powershell -NoExit -Command \"x\"", "powershell -Command \"a\" | head -3", "powershell -Command -", "pwsh 'a.ps1'", "powershell \"a.ps1\"", "powershell -c \"a", "powershellish -c 'x'"] {
            assert!(unwrapped(c).is_none(), "{c}");
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            assert_eq!(unwrapped("powershell -c \"ls '$USERPROFILE' $HOME \\$USERPROFILE\"").unwrap().script, format!("ls '{home}' $HOME $USERPROFILE"));
        }
    }

    #[test]
    fn a_script_in_a_chain_keeps_its_variables() {
        for (c, want) in [
            ("cd a && powershell -Command \"ls | % { $_.Name }; $x = $(Get-Date); $env:TEMP; $HOME\"", "cd a && powershell -Command \"ls | % { \\$_.Name }; \\$x = \\$(Get-Date); \\$env:TEMP; \\$HOME\""),
            ("cd a && powershell -c \"\\$_ 'a`nb'\" | head", "cd a && powershell -c \"\\$_ 'a\\`nb'\" | head"),
            ("dir=/c/x; powershell -c \"Get-Item $dir; $USER; $y\"", "dir=/c/x; powershell -c \"Get-Item $dir; $USER; \\$y\""),
            ("for f in *.png; do powershell -c \"x '$f' $g\"; done", "for f in *.png; do powershell -c \"x '$f' \\$g\"; done"),
            ("cd a && powershell -c \"Get-Item '$(cygpath -w \"$PWD\")'\"", "cd a && powershell -c \"Get-Item '$(cygpath -w \"$PWD\")'\""),
            ("cd a && powershell -File \"$dir/x.ps1\"", "cd a && powershell -File \"$dir/x.ps1\""),
            ("cd a && echo \"$_\"; powershell -c 'ls $_'", "cd a && echo \"$_\"; powershell -c 'ls $_'"),
        ] {
            assert_eq!(run(c), want, "{c}");
            assert_eq!(as_run(want, Dialect::Posix), want, "twice changes nothing");
        }
    }

    /// `ren` gives a name in the same folder, and takes none that is taken.
    #[test]
    fn a_renaming_stays_in_its_folder() {
        let have = Shells { pwsh: None, bash: Some(PathBuf::from("bash.exe")) };
        let bash = |c: &str| {
            let p = pick_from(c, None, &have).unwrap();
            assert!(matches!(p.kind, ShellKind::Bash(_)), "{c}");
            p.command
        };
        const DOES: &str = r#"__q='"' MSYS2_ARG_CONV_EXCL='*' cmd /d /v:on /c 'ren !__q!!__a:/=\!!__q! !__q!!__b:/=\!!__q!'"#;
        for (c, want) in [
            ("ren src\\old.txt new.txt && ls -la src", "__a=src/old.txt __b=new.txt DOES && ls -la src"), ("REN \"a & b.txt\" 'c %d.txt' 2>/dev/null; ls -la", "__a=\"a & b.txt\" __b='c %d.txt' DOES 2>/dev/null; ls -la"),
            ("for f in *.txt; do ren \"$f\" \"${f%.txt}.md\"; done", "for f in *.txt; do __a=\"$f\" __b=\"${f%.txt}.md\" DOES; done"), ("ls -la; ren *.txt *.bak", "ls -la; __a=*.txt __b=*.bak DOES"),
        ] {
            assert_eq!(bash(c), want.replace("DOES", DOES), "{c}");
        }
        // What cannot be told stays, and Bash says that it has no such command.
        for c in ["ls -la; ren a.txt", "ls -la; ren my file.txt b.txt", "ren() { mv -n \"$1\" \"$2\"; }; ren a.txt b.txt; ls -la", "ls -la; echo ren a b", "case $1 in ren) ls;; esac"] {
            assert_eq!(bash(c), c);
        }
        // What is judged is the renaming itself.
        assert_eq!(as_run("ren src\\old.txt new.txt && ls -la src", Dialect::Posix), "ren src/old.txt new.txt && ls -la src");
        let touched = command_risk::touched_paths("ren src\\old.txt new.txt && ls -la src", Dialect::Posix, Some(std::path::Path::new(r"C:\ws")));
        // (Behind them the line is read as it was typed, too.)
        assert_eq!(touched[..2], [PathBuf::from(r"C:\ws\src\old.txt"), PathBuf::from(r"C:\ws\src\new.txt")]);
    }

    /// The same for real, with names that mean something to cmd.exe.
    #[cfg(windows)]
    #[test]
    fn a_file_is_renamed_by_cmd() {
        let Some(bash) = shells().bash else { return };
        let dir = std::env::temp_dir().join(format!("puni-ren-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for f in ["src/old.txt", "new.txt", "a & b.txt", "tệp %PATH% d!x!.txt", "w1.log", "w2.log", "keep.txt"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let run = |c: &str| {
            let p = pick_from(c, Some("bash"), &Shells { pwsh: None, bash: Some(bash.clone()) }).unwrap();
            let mut cmd = std::process::Command::new(&bash);
            cmd.args(["-c", p.command.as_str()]).current_dir(&dir);
            crate::proc::hide_std(&mut cmd).output().unwrap().status.success()
        };
        assert!(run("ren src\\old.txt new.txt && ren \"a & b.txt\" 'c & d.txt' && ren 'tệp %PATH% d!x!.txt' 'tệp ế.txt' && ren *.log *.old"));
        // One that is there already is not written over.
        assert!(!run("ren keep.txt new.txt"));
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["c & d.txt", "keep.txt", "new.txt", "src", "tệp ế.txt", "w1.old", "w2.old"]);
        assert_eq!((std::fs::read_to_string(dir.join("src/new.txt")).unwrap().as_str(), std::fs::read_to_string(dir.join("new.txt")).unwrap().as_str()), ("src/old.txt", "new.txt"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn windows_programs_keep_their_switches() {
        for (c, want) in [
            ("npm run build && taskkill /F /PID 1234", "npm run build && MSYS_NO_PATHCONV=1 taskkill /F /PID 1234"),
            ("cmd /c \"dir /b\" | head", "MSYS_NO_PATHCONV=1 cmd /c \"dir /b\" | head"),
            ("cmd /c dir C:\\Users\\PC | head", "MSYS_NO_PATHCONV=1 cmd /c dir C:\\\\Users\\\\PC | head"),
            ("cmd //c \"echo hi\"", "cmd //c \"echo hi\""),
            ("tasklist | grep node", "tasklist | grep node"),
            ("ls /tmp", "ls /tmp"),
            ("netstat -ano | xargs taskkill /F /PID", "netstat -ano | MSYS_NO_PATHCONV=1 xargs taskkill /F /PID"),
            // Every backslash is one, `*` is for the program, and a folder's
            // last backslash hides no blank.
            ("findstr /s /C:\"a b\" *.ts", "MSYS_NO_PATHCONV=1 findstr /s /C:\"a b\" \"*.ts\""),
            (r#"findstr /s /i "TODO" src\*.js"#, r#"MSYS_NO_PATHCONV=1 findstr /s /i "TODO" "src\\*.js""#),
            (r"findstr TODO src\a.js", r"findstr TODO src\\a.js"),
            ("findstr /n a/b src/a.js", r"MSYS_NO_PATHCONV=1 findstr /n a/b src\\a.js"),
            (r"xcopy src\* dest\ /E /I /Y", r#"MSYS_NO_PATHCONV=1 xcopy "src\\*" "dest\\" /E /I /Y"#),
            (r"xcopy src\ dest\", r#"xcopy "src\\" "dest\\""#),
            (r"robocopy C:\a C:\b\ /MIR > log\r.txt", r#"MSYS_NO_PATHCONV=1 robocopy C:\\a "C:\\b\\" /MIR > log/r.txt"#),
            ("xcopy \"my src\" \"out/x\" /I", r#"MSYS_NO_PATHCONV=1 xcopy "my src" "out\\x" /I"#),
            (r"reg query HKCU\Environment /v TEMP", r"MSYS_NO_PATHCONV=1 reg query HKCU\\Environment /v TEMP"),
            (r"xcopy \\nas\share\a.txt D:\x", r"xcopy \\\\nas\\share\\a.txt D:\\x"),
            // What stands in `$(…)` is Bash's own, in a string as well.
            (r#"cmd //c dir "$(cygpath -w "$PWD")""#, r#"cmd //c dir "$(cygpath -w "$PWD")""#),
            (r#"findstr x "$(cygpath -w "a b/$(basename "$PWD").txt")" src\a.js"#, r#"findstr x "$(cygpath -w "a b/$(basename "$PWD").txt")" src\\a.js"#),
        ] {
            assert_eq!(run(c), want);
        }
    }

    #[test]
    fn paths_of_a_container_are_not_of_this_pc() {
        const ALL: &str = "MSYS2_ARG_CONV_EXCL='*' ";
        let temp = std::env::temp_dir().to_string_lossy().trim_end_matches('\\').replace('\\', "/");
        for (c, want) in [
            ("docker exec web ls /app", format!("{ALL}docker exec web ls /app")),
            ("docker exec -it web cat /etc/hosts | head", format!("{ALL}docker exec -it web cat /etc/hosts | head")),
            ("docker run --rm -v \"$(pwd)\":/app -w /app node:20 npm test", format!("{ALL}docker run --rm -v \"$(cygpath -m \"$(pwd)\")\":/app -w /app node:20 npm test")),
            ("docker run -v $(pwd)/data:/data -v \"$PWD:/app\" -v ${SRC}:/src:ro -v '$x:/y' -v $VOLUMES -v `dirname $a`:/b image ls /", format!("{ALL}docker run -v \"$(cygpath -m \"$(pwd)\")\"/data:/data -v \"$(cygpath -m \"$PWD\"):/app\" -v \"$(cygpath -m \"${{SRC}}\")\":/src:ro -v '$x:/y' -v $VOLUMES -v `dirname $a`:/b image ls /")),
            ("docker run --mount \"type=bind,source=$(pwd),target=/app\" image", format!("{ALL}docker run --mount \"type=bind,source=$(cygpath -m \"$(pwd)\"),target=/app\" image")),
            ("cd a && docker run -w /home/app -e BASE_URL=/api image", format!("cd a && {ALL}docker run -w /home/app -e BASE_URL=/api image")),
            ("docker run --env-file /c/x/.env -v /c/x:/app -v data:/var --mount type=bind,source=/tmp/a,target=/b image ls /c/x", format!("{ALL}docker run --env-file C:/x/.env -v C:/x:/app -v data:/var --mount type=bind,source={temp}/a,target=/b image ls /c/x")),
            ("docker run --env-file=\"$PWD/.env\" -v ~/x:/y image", format!("{ALL}docker run --env-file=\"$(cygpath -m \"$PWD/.env\")\" -v \"$(cygpath -m ~)\"/x:/y image")),
            ("docker compose -f /tmp/c.yml run --rm web ls /srv", format!("{ALL}docker compose -f {temp}/c.yml run --rm web ls /srv")),
            ("winpty docker exec -it web sh -c 'ls /etc'", format!("{ALL}winpty docker exec -it web sh -c 'ls /etc'")),
            ("kubectl exec pod -c app -- ls /etc", format!("{ALL}kubectl exec pod -c app -- ls /etc")),
            ("adb shell ls /etc && adb -s x shell cat /proc/cpuinfo", format!("{ALL}adb shell ls /etc && {ALL}adb -s x shell cat /proc/cpuinfo")),
            ("wsl ls /etc", format!("{ALL}wsl ls /etc")),
            // Only one side is over there.
            ("docker build -f /tmp/Dockerfile --build-arg CONF=/etc/app .", "MSYS2_ARG_CONV_EXCL='CONF=/etc/app' docker build -f /tmp/Dockerfile --build-arg CONF=/etc/app .".into()),
            ("adb push /tmp/a.txt /data/local/tmp", "adb push /tmp/a.txt /data/local/tmp".into()),
            ("adb pull /etc/hosts /tmp/hosts", "MSYS2_ARG_CONV_EXCL='/etc/hosts' adb pull /etc/hosts /tmp/hosts".into()),
            // Git Bash has to turn these.
            ("kubectl apply -f /tmp/x.yaml", "kubectl apply -f /tmp/x.yaml".into()),
            ("adb install /tmp/app.apk", "adb install /tmp/app.apk".into()),
            ("docker cp /tmp/a web:/app", "docker cp /tmp/a web:/app".into()),
            ("docker exec web env", "docker exec web env".into()),
            ("MSYS_NO_PATHCONV=1 docker exec web ls /etc", "MSYS_NO_PATHCONV=1 docker exec web ls /etc".into()),
        ] {
            assert_eq!(run(c), want);
        }
    }

    #[test]
    fn routes_are_no_folders() {
        for (c, args, vars) in [
            ("BASE_PATH=/docs npm run build", "BASE_PATH=/docs", "BASE_PATH="),
            ("export BASE_PATH=/docs; node env.js", "BASE_PATH=/docs", "BASE_PATH="),
            ("env A=1 BASE_PATH='/a b' node env.js /api", "BASE_PATH=/a b;/api", "BASE_PATH="),
            ("node cli.js --base=/shop '/api/x' /c/Users/PC/a.js /home", "--base=/shop;/api/x;/home", ""),
            ("openssl req -x509 -subj \"/CN=localhost/O=a b\"", "/CN=localhost/O=a b", ""),
            ("rg \"/api/\" src", "/api/", ""),
            ("rg '//' src && python x.py \"//h1[@id='a']\" --at=\"//b\"", "//;//h1[@id=;--at=//b", ""),
            ("python args.py \"$(echo a)\" /api", "/api", ""),
            ("docker build --build-arg BASE=/docs .", "BASE=/docs", "BASE="),
            ("a -p/xy @/yy \"/api/$id\" \"it's/not\" /qq; b (/zz)", "-p/xy;@/yy;/api/;/qq;/zz", ""),
            ("X=/docs a; X=/c/x b", "X=/docs", ""),
            ("MSYS_NO_PATHCONV=1 tree /A | tail -1 && node a.js /api", "/api", ""),
        ] {
            let set = |name: &str, v: &str| if v.is_empty() { String::new() } else { format!(" {name}='{v}'") };
            assert_eq!(keep_routes(c), Some(format!("export{}{}", set("MSYS2_ARG_CONV_EXCL", args), set("MSYS2_ENV_CONV_EXCL", vars))), "{c}");
            assert!(!run(c).contains("MSYS2_"), "{c}");
        }
        for c in ["python /c/Users/a.py /tmp/x", "ls /usr/bin src/a ./b ../c", "curl http://localhost:3000/api", "git log a/b", "sed s/a/b/ x", "cat <<EOF\n/api\nEOF", "curl -H 'x: /api' a.b", "BASE=/c/x node a.js", "cmd //c dir //server/share", "cmd //c dir | rg '//'", "MSYS2_ARG_CONV_EXCL='/' node a.js --x / C:/y", "echo hi"] {
            assert_eq!(keep_routes(c), None, "{c}");
        }
        // `/` alone would stand for every path: it is said where it is.
        assert_eq!(run("node a.js --x / /c/y && ls /"), "MSYS2_ARG_CONV_EXCL='/' node a.js --x / C:/y && ls /");
    }

    #[test]
    fn the_exit_code_of_powershell_is_bashs_own() {
        assert_eq!(run("npm test 2>/dev/null; echo \"exit: $LASTEXITCODE\" ${LastExitCode}"), "npm test 2>/dev/null; echo \"exit: $?\" $?");
        for c in ["ls -la; echo '$LASTEXITCODE'", "ls -la; pwsh -c \"x; exit \\$LASTEXITCODE\"", "ls -la; echo \\$LASTEXITCODE", "cat > a.ps1 <<'EOF'\nexit $LASTEXITCODE\nEOF"] {
            assert_eq!(as_run(c, Dialect::Posix), c);
        }
    }

    #[test]
    fn the_code_page_is_set_only_for_programs_of_windows() {
        for c in ["tasklist | grep x", "cd a && dotnet build", "powershell -c 'x'", "FOO=1 ./a.exe"] {
            assert!(needs_code_page(c), "{c}");
        }
        for c in ["cd a && cargo test 2>&1 | tail -5", "ls; cat a", "FOO=1 python a.py", "cat <<'EOF' > a\ntasklist\nEOF"] {
            assert!(!needs_code_page(c), "{c}");
        }
    }

    #[test]
    fn a_command_sent_to_the_background_becomes_a_session() {
        for (c, want) in [("python -m http.server 8123 &", "python -m http.server 8123"), ("cd a && nohup node s.js > log.txt 2>&1 &\n", "cd a && node s.js > log.txt 2>&1"), ("npm run dev & disown", "npm run dev")] {
            assert_eq!(detached(c).as_deref(), Some(want));
        }
        for c in ["a && b", "a & b", "a & b &", "echo 'x &'", "echo a \\&", "npm test 2>&1", "&", "cat <<E &\nx\nE\n"] {
            assert_eq!(detached(c), None, "{c}");
        }
    }

    #[test]
    fn stderr_is_not_merged_where_only_puni_reads_it() {
        let t = |c: &str| without_merge(c).into_owned();
        assert_eq!(t("cargo build --a=b 2>&1"), "cargo build --a=b ");
        assert_eq!(t("a 2>&1; b 2>&1 && c 2>&1\nd"), "a ; b  && c \nd");
        for c in ["$o = npm test 2>&1; $o", "a 2>&1 | select -First 3", "$x = & {\n npm t 2>&1\n}", "(a 2>&1)", "echo 'a 2>&1'", "@'\nit's a 2>&1\n'@ | Set-Content a.txt"] {
            assert_eq!(t(c), c);
        }
    }

    /// A log is read later, by others too: what went to stderr belongs into it.
    #[test]
    fn a_log_keeps_what_went_to_stderr() {
        let t = |c: &str| without_merge(c).into_owned();
        for c in ["$env:CI='1'; npm test > test.log 2>&1; Get-Content test.log -Tail 40", "a >> b.log 2>&1", "a > \"x y.log\" 2>&1 && b", "a 1> $f 2>&1 # why", "a *> b.log; $?"] {
            assert_eq!(t(c), c);
        }
        // Only what is set in front of it says what becomes of the records.
        for p in ["$ErrorActionPreference = 'Continue'; Stop-Process -Name node -ErrorAction SilentlyContinue", "$old = $ErrorActionPreference; $ErrorActionPreference = 'Stop'; c; $ErrorActionPreference = \"Continue\"", "# $ErrorActionPreference = 'Stop'\nc", "if ($ErrorActionPreference -eq 'Stop') { c }; $myErrorActionPreference = 'Stop'"] {
            let c = format!("{p}; a > b.log 2>&1; $ErrorActionPreference = 'Stop'");
            assert_eq!(t(&c), c);
        }
        // Here the first record would end the script, or all would be dropped.
        for p in [
            "$ErrorActionPreference = 'Stop'", "$ErrorActionPreference='SilentlyContinue'", "$global:erroractionpreference = \"Ignore\"", "$ErrorActionPreference = [System.Management.Automation.ActionPreference]::Stop", "$ErrorActionPreference = 1", "Set-Variable -Name ErrorActionPreference -Value Stop",
            "if ($x) { $ErrorActionPreference = 'Stop' }", "$ErrorActionPreference = 'Stop'; & { $ErrorActionPreference = 'Continue' }",
        ] {
            assert_eq!(t(&format!("{p}; a > b.log 2>&1; $?")), format!("{p}; a > b.log ; $?"));
        }
        for (c, want) in [
            ("a > b.log; c 2>&1", "a > b.log; c "), ("a > b.log && c 2>&1", "a > b.log && c "), ("a > b.log 2>&1; c 2>&1", "a > b.log 2>&1; c "), ("a > $null 2>&1; if ($?) { b }", "a > $null ; if ($?) { b }"), ("a 2> b.log; c 2>&1", "a 2> b.log; c "), ("'a > b' | c; d 2>&1", "'a > b' | c; d "),
        ] {
            assert_eq!(t(c), want);
        }
        // Whoever asks behind it whether the program has worked is told so.
        for (c, want) in [("$?; a > b.log 2>&1; if ($?) { c }", "$?; a > b.log 2>&1@; if ($?) { c }"), ("a > b.log 2>&1 # why\n\"$?\"; a > b.log 2>&1", "a > b.log 2>&1@ # why\n\"$?\"; a > b.log 2>&1"), ("a > b.log 2>&1 && c; $?", "a > b.log 2>&1 && c; $?")] {
            assert_eq!(t(c), want.replace('@', LOGGED));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_log_of_powershell_is_whole() {
        let dir = std::env::temp_dir().join(format!("puni-log-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("p.cmd"), "@echo off\r\necho out\r\necho wrong 1>&2\r\nexit /b %1\r\n").unwrap();
        let script = pick_from(
            "$n = 1; .\\p.cmd 0 > a.log 2>&1; if ($?) { 'one worked' }; .\\p.cmd 3 > b.log 2>&1; \"two: $? $LASTEXITCODE\"; .\\p.cmd 0 > c.log 2>&1 && echo three\n\
             .\\p.cmd 3 > b.log 2>&1; if ($?) { 'four worked' }; if (-not $?) { 'four failed' }; .\\p.cmd 0 > a.log 2>&1; if (-not $?) { 'five failed' }; if ($?) { 'five worked' }\n\
             .\\p.cmd 0 > a.log 2>&1; Copy-Item none.txt dist -ErrorAction Ignore; if ($?) { 'copied' } else { 'not copied' }\n\
             $ErrorActionPreference = 'SilentlyContinue'; .\\p.cmd 0 > d.log 2>&1; 'end'",
            None,
            &Shells::default(),
        )
        .unwrap();
        assert_eq!(script.kind, ShellKind::PowerShell);
        let mut c = std::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", script.command.as_str()]).current_dir(&dir);
        let out = crate::proc::hide_std(&mut c).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        assert_eq!(said, "one worked\ntwo: False 3\nthree\nfour failed\nfive worked\nnot copied\nend\n", "{}", script.command);
        // What the last log cannot have comes here.
        assert!(String::from_utf8_lossy(&out.stderr).contains("wrong"), "{}", script.command);
        for f in ["a.log", "b.log", "c.log"] {
            // (Written in UTF-16 here: PUNI's own start of a script is not there.)
            let log = String::from_utf8_lossy(&std::fs::read(dir.join(f)).unwrap()).replace('\0', "");
            assert!(log.contains("out") && log.contains("wrong"), "{f}: {log}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chains_are_rewritten() {
        assert_eq!(chains_for_ps51("git status"), "git status");
        assert_eq!(chains_for_ps51("echo 'a && b'"), "echo 'a && b'");
        let t = chains_for_ps51("a x && b \"1 && 2\" || c; d");
        let body = t.split_once('\n').unwrap().1;
        assert_eq!(
            body,
            "$global:LASTEXITCODE=$null; a x; $__t=__ok $?; if($__t){ $global:LASTEXITCODE=$null; b \"1 && 2\"; $__t=__ok $? }; if(-not $__t){ $global:LASTEXITCODE=$null; c; $__t=__ok $? }; $__t=$null; d"
        );
        // Inside blocks, and with a comment at the end of the line.
        let t = chains_for_ps51("if ($x) { a && b } # why && how\nc");
        assert!(t.contains("if ($x) {$global:LASTEXITCODE=$null; a;") && t.ends_with("} \nc"), "{t}");
        // Broken quoting is left for PowerShell to complain about.
        assert_eq!(chains_for_ps51("a && 'b"), "a && 'b");
        // What has to come first in a script stays there.
        for (first, rest) in [("using namespace System.IO", "\na && b"), ("param($x = (1 + 2))", "\na && b"), ("using module .\\a.psm1", "; a && b")] {
            let t = chains_for_ps51(&format!("{first}{rest}"));
            assert!(t.starts_with(&format!("{first}\nfunction __ok(")) && t.ends_with("b; $__t=__ok $? }"), "{t}");
        }
    }

    #[test]
    fn a_line_that_ends_by_itself_is_told_from_one_that_stays() {
        for c in ["node server.js & sleep 3; curl localhost:3000", "npm run dev & echo hi", "node a.js & PID=$!; sleep 2; kill $PID; wait $PID", "npm run test:e2e", "npx start-server-and-test start http://localhost:3000 test", "cd web && npm run test:e2e 2>&1 | tail -20; echo \"code $?\"", "npx playwright test", "npm run build && npm run test:e2e",
            "npm run test:e2e | Select-Object -Last 20; Write-Host $LASTEXITCODE", "npm run build:a & npm run build:b & wait"] {
            assert!(ends_by_itself(c), "{c}");
        }
        for c in ["node server.js", "node api.js & node web.js & wait", "npm run api &\nnpm run web &\nwait", "node api.js & A=$!; echo \"$A\"; wait $A", "(node a.js & node b.js & wait)", "npm run build && node server.js", "python app.py", "npm run dev"] {
            assert!(!ends_by_itself(c), "{c}");
        }
    }

    #[test]
    fn dot_net_writes_without_a_mark() {
        let own = "([Text.UTF8Encoding]::new($false))";
        for c in ["[IO.File]::WriteAllText(\"$PWD\\a.json\", $t, X)", "$e = X; $e.GetBytes('ế')", "X.GetString($b) # x"] {
            for name in ["[Text.Encoding]::UTF8", "[System.Text.Encoding]::utf8"] {
                assert_eq!(without_mark(&c.replace('X', name)), c.replace('X', own));
            }
        }
        for c in ["Set-Content a.ps1 '[Text.Encoding]::UTF8'", "[Text.Encoding]::Unicode", "echo a # [Text.Encoding]::UTF8", "echo '"] {
            assert_eq!(without_mark(c), c);
        }
    }

    #[test]
    fn servers_and_exit_codes() {
        for c in ["npm run dev", "npx vite --port 3000", "python -m http.server 8000", "uvicorn app:app --reload", "docker compose up", "cargo watch -x test", "npx tsc --watch", "Get-Content a.log -Wait", "npx vite", "npx tsc -w", "tail -f x.log", "npm start", "yarn dev", "pnpm --filter web dev", "cd web && npm run start:dev", "uv run uvicorn app:app", "python manage.py runserver", "flask --app x run", "php -S localhost:1", "cross-env A=1 vite", "npm run test:watch", "powershell -Command \"npm run dev\"",
            "sleep 1 & npm run dev", "npm run dev & npm run start:api & wait", "node api.js &\nnpm run dev &\necho \"web $!\"\nwait"] {
            assert!(is_server(c), "{c}");
        }
        for c in ["npm run build", "npx vite build", "docker compose up -d", "cargo test", "npm test", "python app.py", "npx vitest run", "npm install vite", "pip install uvicorn fastapi", "npm test -w packages/api", "grep -rn -w foo .", "Start-Process setup.exe -Wait", "npm i mongodb", "cat vite.config.ts",
            "npm run build:dev", "git commit -m 'npm run dev'", "npm run dev & sleep 3; curl localhost:3000", "npx storybook build", "python -m pytest", "tail -20 a.log", "docker-compose down", "npx jest --watch=false"] {
            assert!(!is_server(c), "{c}");
        }
        assert!(says_ready("  ➜  Local:   http://localhost:5173/") && says_serving("  ➜  Local:   http://localhost:5173/") && !says_listening("  ➜  Local:   http://localhost:5173/"));
        assert!(says_ready("✓ Compiled successfully") && !says_serving("✓ Compiled successfully"));
        for line in ["Server is running on port 3000", "Tomcat started on port 8080 (http) with context path '/'"] {
            assert!(says_ready(line) && !says_listening(line), "{line}");
        }
        assert!(says_listening("Server listening on port 3000") && !says_ready("connection to server at \"localhost\" (::1), port 5432 failed: Is the server running on that host?"));
        // Django looks for changes before its server is up.
        assert!(says_ready("Found 0 errors. Watching for file changes.") && says_watching("Found 0 errors. Watching for file changes.") && !says_ready("Watching for file changes with StatReloader\nPerforming system checks..."));
        let says = |c: &str, code: i32, dialect: Dialect, output: &str| exit_meaning(c, code, dialect, output).unwrap_or_default();
        let bash = |c: &str, output: &str| says(c, 1, Dialect::Posix, output);
        for c in ["git grep foo", "rg foo | select -First 5", "findstr x a.txt"] {
            assert!(says(c, 1, Dialect::PowerShell, "").ends_with("nothing matched"), "{c}");
        }
        for c in ["ls | grep foo", "grep -q x a && echo yes", "cat a | sort | grep x"] {
            assert!(bash(c, "").ends_with("nothing matched"), "{c}");
        }
        assert!(says("robocopy a b /e", 3, Dialect::PowerShell, "x").contains("success") && says("robocopy a b | tail -3", 3, Dialect::Posix, "x").contains("success"));
        for (c, code) in [("grep foo a; cargo test", 1), ("grep foo a", 2), ("cargo test 2>&1 | tail -40", 1), ("grep foo a | python x.py", 1), ("cat a | head", 1), ("npm test && echo ok", 1), ("robocopy a b", 9)] {
            assert_eq!(exit_meaning(c, code, Dialect::Posix, ""), None, "{c}");
        }
        // Whose code is it? `grep` found something, so the tests failed.
        assert_eq!(bash("python -m pytest -q 2>&1 | grep -E 'passed|failed'", "1 failed, 1 passed"), "");
        assert!(bash("npm test | grep -c x", "  \n").ends_with("nothing matched, unless npm itself ended with that code"));
        // A program that says itself what is wrong.
        assert_eq!(bash("findstr TODO a.js", "FINDSTR: Cannot open a.js"), "");
        assert_eq!(bash("find nothere -name x", "find: ‘nothere’: No such file or directory"), "");
        assert!(bash("find . -name x", "find: ‘./a’: Permission denied\n./b/x").contains("results above are valid"));
        assert_eq!(says("git diff --stat @{1}", 1, Dialect::PowerShell, "Missing '=' operator\n    + FullyQualifiedErrorId : ParserError"), "");
        assert!(says("git diff --quiet", 1, Dialect::PowerShell, "").contains("differences"));
    }

    /// Behind `&&` nothing runs when the one before has failed, but the line ends
    /// with a code all the same.
    #[test]
    fn a_failure_in_front_of_the_last_command_stays_one() {
        let said = |c: &str, output: &str| exit_meaning(c, 1, Dialect::Posix, output).unwrap_or_default();
        for c in [
            "npm test && git diff --stat", "npx eslint . && grep -rn TODO src", "cd web && npm test && grep -c x log", "npm test 2>&1 | tail -5 && diff a b", "npm test && ls | grep foo", "npm test && grep -q x log && echo yes", "npm test && test -f a.js", "npm run build && robocopy dist out /E",
            "(cd web && npm test) && grep x log", "V=$(npm run -s version) && grep \"$V\" log", "set -e\nnpm test\ngrep x log", "set -euo pipefail; cargo build; which foo", "npm test || exit 1; grep x log",
        ] {
            assert_eq!(said(c, "1 failed, 3 passed"), "", "{c}");
        }
        for c in ["npm test && git diff --stat", "npm test 2>&1 | Select-String failed", "npm test; Get-Content log | Select-String x", "Select-String x nothere.txt"] {
            assert_eq!(exit_meaning(c, 1, Dialect::PowerShell, "1 failed"), None, "{c}");
        }
        // Whose code it is stays clear behind what only looks or says why it failed,
        // and where the one before does not end the line.
        for c in [
            "cd web && grep -rn TODO src", "mkdir -p out && grep x a > out/x", "cat a && grep -q x a && echo yes", "git status && git grep foo", "(cd web && ls) && grep x a", "npm test; grep x log", "npm test || grep x log", "set -e; cd web; grep x a", "set -o pipefail; npm test; grep x log", "grep -q x a && grep y b",
        ] {
            assert_eq!(said(c, ""), "exit code 1 here means: nothing matched", "{c}");
        }
        assert_eq!(said("[ -f a ] && grep x a", ""), "exit code 1 here means: the test is false, or nothing matched");
        assert_eq!(said("cd web && grep x a", "/usr/bin/bash: line 1: cd: web: No such file or directory"), "");
        assert!(said("npm run build && robocopy dist out /E", "built\n   ROBOCOPY     ::     Robust File Copy for Windows").contains("success"));
        // Without its header nobody knows whose code it is; where the header is
        // missed, robocopy never ran.
        for c in ["npm run build && robocopy dist out /E /NFL /NDL /NJH /NJS", "npm run build && robocopy dist out /E > copy.log", "npm run build && robocopy dist out /E | tail -3", "npm run build || exit 1; robocopy dist out /E /njh"] {
            for dialect in [Dialect::Posix, Dialect::PowerShell] {
                for code in [1, 3] {
                    let m = exit_meaning(c, code, dialect, "built in 2s").unwrap_or_default();
                    assert!(m.starts_with("robocopy's codes 0 to 7 mean success") && (m.contains(", unless ") || c.contains("||") && code == 3), "{c} {code}: {m}");
                }
                assert_eq!(exit_meaning(c, 8, dialect, "built in 2s"), None, "{c}");
            }
        }
        for c in ["npm run build && robocopy dist out /E", "npm run build && robocopy dist out /E 2>&1 || echo no", "npm run build && robocopy dist out /E 2>$null"] {
            for output in ["src/a.ts(1,7): error TS2322", "built in 2s"] {
                assert_eq!(exit_meaning(c, 2, Dialect::PowerShell, output), None, "{c}");
            }
        }
        // The build says itself that it has failed, wherever robocopy's words go.
        for c in ["npm run build && robocopy dist out /E /NFL /NDL /NJH /NJS", "npm run build && robocopy dist out /E > copy.log", "npm run build && robocopy dist out /E /LOG:copy.log", "npm run build && robocopy dist out /E | tail -3", "npm run build || exit 1; robocopy dist out /E /njh"] {
            for output in ["> tsc\n\nsrc/a.ts(1,7): error TS2322: Type\nnpm error code 1", "npm ERR! code ELIFECYCLE", " ERR_PNPM_RECURSIVE_RUN_FIRST_FAIL  web", "error[E0308]: mismatched types"] {
                assert_eq!(said(c, output), "", "{c}: {output}");
            }
            assert!(said(c, "npm warn deprecated a@1\nerrors.js  2 kB\n✓ built in 2s").contains("success"), "{c}");
        }
        assert_eq!(said("cd web && robocopy dist out /E /NJH", "/usr/bin/bash: line 1: cd: web: No such file or directory"), "");
        assert_eq!(said("cd web && robocopy dist out /E /NJH", ""), "robocopy's codes 0 to 7 mean success");
    }

    #[test]
    fn a_program_nobody_listened_to_has_not_failed() {
        let python = "0\n1\nTraceback (most recent call last):\n  File \"list.py\", line 1, in <module>\nOSError: [Errno 22] Invalid argument";
        let large = "xxxTraceback (most recent call last):\n  File \"list.py\", line 1, in <module>\nBrokenPipeError: [Errno 32] Broken pipe";
        let node = "1\nnode:events:487\n      throw er; // Unhandled 'error' event\n\nError: EPIPE: broken pipe, write {\n  errno: -4047,\n  syscall: 'write',\n  code: 'EPIPE'\n}\n\nNode.js v24.15.0";
        let cut = |c: &str, output: &str| cut_off(c, 1, Dialect::Posix, output).is_some();
        for c in [
            "python list.py | head -3", "python list.py | head -20 && echo NEXT", "cd a && python list.py | sort | head", "python list.py | grep -m1 x", "python list.py | grep -qi x && git push | tail -1", "python list.py | sed 5q", "python list.py | awk 'NR==3{exit}'", "for i in 1 2; do python list.py | head -1; done",
            "for i in 1 2; do python list.py; done | head -1",
        ] {
            assert!(cut(c, python) && cut(c, large) && cut(c, node), "{c}");
        }
        for (c, output) in [
            ("python list.py | tail -3", python), ("python list.py | node a.js", python), ("python list.py", python), ("python list.py | head -3; python b.py", python), ("python list.py | head -3", "Traceback (most recent call last):\nOSError: [Errno 22] Invalid argument: 'a?b'"),
            ("python list.py | head -3", "1\nValueError: x"), ("npm test | head -3", "1 failed"), ("python a.py | head -3; python b.py | head -3", format!("{python}\nSyntaxError: invalid syntax").as_str()),
        ] {
            assert!(!cut(c, output), "{c}: {output}");
        }
        assert!(cut_off("python list.py | head -3", 2, Dialect::Posix, python).is_none() && cut_off("npm test | head", 141, Dialect::Posix, "").is_some());
        // What it said went the same way: that can only be guessed at.
        let perhaps = |c: &str, output: &str| perhaps_cut_off(c, 1, Dialect::Posix, output);
        for c in ["python a.py 2>&1 | head -2", "python a.py 2>&1 | head -n 2", "python a.py 2>&1 | head -n2 && ls", "python a.py 2>/dev/null | head --lines=2"] {
            assert!(perhaps(c, "1\n2"), "{c}");
        }
        for (c, output) in [("python a.py 2>&1 | head -3", "1\n2"), ("python a.py 2>&1 | head", "1\n2"), ("python a.py 2>&1 | tail -2", "1\n2"), ("python a.py", "1\n2"), ("python a.py 2>&1 | head -c 2", "1\n2"), ("python a.py | head -2", "1\n2")] {
            assert!(!perhaps(c, output), "{c}");
        }
        // PowerShell ends the program itself.
        let select = |c: &str| cut_off(c, -1, Dialect::PowerShell, "x").is_some();
        assert!(select("npm install | Select-Object -First 5") && select("$l = git log | select -First 1; Write-Output $l"));
        assert!(!select("cmd /c exit -1") && !select("npm install | Select-Object -Last 5") && cut_off("npm install | Select-Object -First 5", 1, Dialect::PowerShell, "x").is_none());
        // Behind a program that only looks the chain goes on.
        let goes_on = |c: &str| chains_for_ps51(c).contains("-eq -1");
        assert!(goes_on("git log | Select-Object -First 1 && Write-Output x") && !goes_on("npm install | Select-Object -First 1 && Write-Output x") && !goes_on("git log && Write-Output x"));
    }
}
