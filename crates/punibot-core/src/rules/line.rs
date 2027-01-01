//! A command line as its parts hang together: which of them decide how it
//! ends, and what stands in front of a commit.
//!
//! A check has passed only when its own exit code says so. After `npm run
//! lint; echo done`, `npm run lint || true` or `true || npm run lint` the line
//! ends well whatever lint found, or without running it. And a commit waits
//! for a check only behind `&&` (or PowerShell's `if ($?)`).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::actions::{self, git_words, run_matches};
use super::scripts::{handed_on, package_lines, scripts_of};
use super::{Check, Item, Rule};
use crate::coding::check_commands;
use crate::coding::command_files::first_word;
use crate::coding::command_risk::{self, Dialect, Risk, Run};
use crate::coding::command_runs::package_json;
use crate::coding::project_commands::only_talks;
use crate::state::WorkspaceScope;
use crate::tools::shell_pick::{as_run, calculation, HereDoc};

/// Shells in shells, scripts that run scripts: how deep they are followed.
const DEEPEST: usize = 5;

/// Programs that run what stands in the command itself (`python -c "…"`).
pub(super) const INTERPRETERS: &[&str] = &["python", "python3", "py", "node", "deno", "bun", "ruby", "perl", "php", "osascript"];

// ------------------------------------------------------------------- parts

/// What stands between a command and the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `&&`
    And,
    /// `||`
    Or,
    /// `|`
    Pipe,
    /// `;`, a new line: whatever became of it.
    Next,
    /// `&`: it runs beside what follows.
    Apart,
    End,
}

/// One command of a line. Brackets and blocks stay in one piece.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    text: String,
    /// Where it begins in the line (bytes).
    at: usize,
    then: Op,
    /// The text of a heredoc it is given.
    fed: String,
}

fn escape_of(d: Dialect) -> char {
    match d {
        Dialect::Posix => '\\',
        Dialect::PowerShell => '`',
        Dialect::Cmd => '^',
    }
}

/// The index behind what opens at `i`: a quoted text, or a bracket with
/// everything in it.
fn behind(c: &[char], i: usize, d: Dialect) -> usize {
    let close = match c[i] {
        '(' => ')',
        '{' => '}',
        q => q,
    };
    let quote = close == c[i];
    // Here-documents whose text begins with the next line. (Inside `$( )` more
    // than its word may stand in the last one; in `(( ))` a `<<` moves bits.)
    let mut docs: Vec<HereDoc> = Vec::new();
    let inserted = (close == ')' && i > 0 && matches!(c[i - 1], '$' | '<' | '>')).then_some(')');
    let feeds = d == Dialect::Posix && !quote && calculation(c, i).filter(|_| close == ')').is_none();
    let mut k = i + 1;
    while k < c.len() {
        let x = c[k];
        if x == close {
            // '' and "" stand for the mark itself in PowerShell.
            if quote && d == Dialect::PowerShell && c.get(k + 1) == Some(&close) {
                k += 2;
                continue;
            }
            return k + 1;
        }
        k = match x {
            _ if quote && close == '\'' => k + 1,
            _ if x == escape_of(d) => k + 2,
            '$' if quote && c.get(k + 1) == Some(&'(') => behind(c, k + 1, d),
            _ if quote => k + 1,
            '<' if feeds && c[k - 1] != '<' && c.get(k + 1) == Some(&'<') && c.get(k + 2) != Some(&'<') => match HereDoc::read(c, k + 2) {
                Some((doc, end)) => {
                    docs.push(doc);
                    end
                }
                None => k + 2,
            },
            '\n' if !docs.is_empty() => std::mem::take(&mut docs).iter().fold(k + 1, |at, doc| doc.end(c, at, inserted).filter(|e| !e.loose).map_or(c.len(), |e| e.next)),
            '\'' if d != Dialect::Cmd => behind(c, k, d),
            '"' | '(' | '{' => behind(c, k, d),
            '`' if d == Dialect::Posix => behind(c, k, d),
            '#' if d != Dialect::Cmd && c[k - 1].is_whitespace() => k + c[k..].iter().take_while(|x| **x != '\n').count(),
            _ => k + 1,
        };
    }
    c.len()
}

/// The commands of `text`, each with what stands behind it.
fn parts(text: &str, d: Dialect) -> Vec<Part> {
    let (posix, power, cmd) = (d == Dialect::Posix, d == Dialect::PowerShell, d == Dialect::Cmd);
    let c: Vec<char> = text.chars().collect();
    let bytes: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
    let mut out: Vec<Part> = Vec::new();
    let mut cur = String::new();
    let mut from = 0;
    // Here-documents whose text begins with the next line, and whose they are.
    let mut docs: Vec<(HereDoc, usize)> = Vec::new();
    let mut feeds: Vec<(usize, String)> = Vec::new();
    // Up to here a `<<` moves bits: `${a[1<<2]}`, `$[1<<2]`.
    let mut sums = 0;
    let mut i = 0;
    while i < c.len() {
        let (x, next) = (c[i], c.get(i + 1).copied());
        let before = cur.chars().next_back();
        let fresh = cur.trim().is_empty();
        let word_starts = before.is_none_or(char::is_whitespace);
        if fresh && !x.is_whitespace() {
            from = bytes[i];
        }
        if posix && x == '$' && matches!(next, Some('{' | '[')) {
            sums = sums.max(calculation(&c, i).unwrap_or(0));
        }
        let mut span = 1;
        let op = match x {
            _ if x == escape_of(d) => {
                // Before a line break it joins the lines; Bash puts nothing in
                // its place.
                match next {
                    Some('\n') if posix => {}
                    Some('\n') => cur.push(' '),
                    n => {
                        cur.push(x);
                        cur.extend(n);
                    }
                }
                i += 2;
                continue;
            }
            '#' if !cmd && word_starts => {
                i += c[i..].iter().take_while(|x| **x != '\n').count();
                continue;
            }
            '<' if power && next == Some('#') => {
                i = (i..c.len()).find(|k| c[*k] == '#' && c.get(k + 1) == Some(&'>')).map_or(c.len(), |k| k + 2);
                continue;
            }
            '@' if power && matches!(next, Some('\'' | '"')) && matches!(c.get(i + 2), Some('\n' | '\r')) => {
                // A here-string: up to its mark at the start of a line.
                let mark = next.unwrap_or('\'');
                let end = (i + 2..c.len()).find(|k| c[*k] == '\n' && c.get(k + 1) == Some(&mark) && c.get(k + 2) == Some(&'@')).map_or(c.len(), |k| k + 3);
                cur.extend(&c[i..end]);
                i = end;
                continue;
            }
            '<' if posix && i >= sums && next == Some('<') && c.get(i + 2) != Some(&'<') && before != Some('<') => {
                let read = HereDoc::read(&c, i + 2);
                i = read.as_ref().map_or(i + 2, |(_, end)| *end);
                docs.extend(read.map(|(doc, _)| (doc, out.len())));
                continue;
            }
            // In Bash `{` is a block only as a word of its own.
            '{' if cmd || posix && !(word_starts && next.is_none_or(char::is_whitespace)) => None,
            '(' if cmd && !fresh => None,
            '\'' if cmd => None,
            '`' if !posix => None,
            '\'' | '"' | '`' | '(' | '{' => {
                let end = behind(&c, i, d).clamp(i + 1, c.len());
                cur.extend(&c[i..end]);
                i = end;
                continue;
            }
            // `[[ a && b ]]`
            '&' | '|' if posix && cur.trim_start().starts_with("[[") && !cur.contains("]]") => None,
            '&' if next == Some('&') => {
                span = 2;
                Some(Op::And)
            }
            // `2>&1`, `&> file`
            '&' if matches!(before, Some('>' | '<')) || next == Some('>') => None,
            // PowerShell calls what follows: `& tool`, `$x = & tool`.
            '&' if power && (fresh || cur.trim_end().ends_with('=')) => None,
            '&' => Some(if cmd { Op::Next } else { Op::Apart }),
            '|' if next == Some('|') => {
                span = 2;
                Some(Op::Or)
            }
            '|' if before == Some('>') => None,
            '|' => {
                span = if posix && next == Some('&') { 2 } else { 1 };
                Some(Op::Pipe)
            }
            ';' if !cmd => {
                span = if next == Some(';') { 2 } else { 1 };
                Some(Op::Next)
            }
            '\n' => Some(Op::Next),
            _ => None,
        };
        let Some(op) = op else {
            cur.push(x);
            i += 1;
            continue;
        };
        i += span;
        if x == '\n' {
            for (doc, whose) in std::mem::take(&mut docs) {
                // (Without a proper end all that is left is its text to Bash.)
                let end = doc.end(&c, i, None).filter(|e| !e.loose);
                feeds.push((whose, doc.text(&c[i..end.map_or(c.len(), |e| e.text)])));
                i = end.map_or(c.len(), |e| e.next);
            }
        }
        // (A line break behind `&&` or `|` goes on with the same line.)
        if !cur.trim().is_empty() {
            out.push(Part { text: cur.trim().to_string(), at: from, then: op, fed: String::new() });
        }
        cur.clear();
    }
    if !cur.trim().is_empty() {
        out.push(Part { text: cur.trim().to_string(), at: from, then: Op::End, fed: String::new() });
    } else if let Some(last) = out.last_mut().filter(|p| p.then == Op::Next) {
        last.then = Op::End;
    }
    for (whose, body) in feeds {
        if let Some(p) = out.get_mut(whose) {
            p.fed.push_str(&body);
        }
    }
    out
}

/// A shell, as far as it matters here.
#[derive(Debug, Clone, Copy)]
struct Shell {
    d: Dialect,
    /// A program that fails in a pipe makes the whole pipe fail: in Bash as
    /// PUNI starts it (`shell_pipes`), and in PowerShell, which keeps the
    /// program's code.
    pipes: bool,
}

impl Shell {
    /// The shell PUNI runs `text` in.
    fn of(text: &str, d: Dialect) -> Self {
        Shell { d, pipes: d != Dialect::Cmd && !text.contains("+o pipefail") }
    }

    /// A shell a command starts (`bash -c "…"`, a script).
    fn inner(text: &str, d: Dialect) -> Self {
        Shell { d, pipes: d == Dialect::PowerShell || d == Dialect::Posix && text.contains("pipefail") && !text.contains("+o pipefail") }
    }
}

/// A line taken apart, with what is known about each part.
struct Line {
    sh: Shell,
    parts: Vec<Part>,
    /// `set -e` holds: a command that fails ends the script.
    strict: Vec<bool>,
    /// Stands in an `if` or a loop: it may not run, or run more than once.
    inside: Vec<bool>,
    /// The line gives a name another meaning first (`npm() { true; }`): what
    /// runs under it afterwards tells nothing.
    shadowed: bool,
}

impl Line {
    fn new(text: &str, sh: Shell) -> Self {
        static NEW_NAME: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?im)(?:^|[;&|{(]|\bthen\b|\bdo\b)\s*(?:function\s+[\w.:-]+|[\w.-]+\s*\(\s*\)\s*\{|alias\s+[\w.-]+=|(?:set|new)-alias\b|(?:sal|nal)\s)").expect("definitions"));
        let parts = parts(text, sh.d);
        let (mut deep, mut on) = (0, false);
        let (mut strict, mut inside) = (Vec::new(), Vec::new());
        for p in &parts {
            let was = deep;
            if sh.d == Dialect::Posix {
                deep += nesting(&p.text);
                on = errexit(&p.text).unwrap_or(on);
            }
            strict.push(on);
            inside.push(was > 0 || deep > 0);
        }
        Self { sh, parts, strict, inside, shadowed: NEW_NAME.is_match(text) }
    }

    /// Adds the commands of part `i`. `text`: the whole line, begun in `cwd`.
    fn spread(&self, text: &str, i: usize, cwd: Option<&Path>, sure: bool, level: usize, out: &mut Vec<Step>) {
        let first = out.len();
        spread(&self.parts[i].text, self.sh, folder_at(text, self.parts[i].at, self.sh.d, cwd), sure, level, out);
        if let Some(s) = out.get_mut(first).filter(|_| i > 0 && self.parts[i - 1].then == Op::Pipe) {
            s.piped = true;
        }
    }

    /// Nothing in front of it (`true || …`) can have kept it from running
    /// while the line goes on all the same.
    fn runs(&self, i: usize) -> bool {
        !self.shadowed && self.parts[..i].iter().rev().find(|p| p.then != Op::Pipe).is_none_or(|p| p.then != Op::Or)
    }

    /// Behind a pipe the line still ends with the code of part `i`: not with
    /// that of `grep -q` or `diff`, which is an answer.
    fn tells_behind_a_pipe(&self, i: usize) -> bool {
        self.sh.pipes && !(self.sh.d == Dialect::Posix && crate::tools::shell_pipes::loses_its_answer(&unwrapped(&self.parts[i].text, self.sh.d)))
    }

    /// The part has worked, or the line would not have ended with 0.
    fn passed(&self, i: usize) -> bool {
        if self.inside[i] || !self.runs(i) {
            return false;
        }
        let mut chained = false;
        for p in &self.parts[i..] {
            match p.then {
                Op::And => chained = true,
                Op::Pipe if self.tells_behind_a_pipe(i) => {}
                Op::End => return true,
                // (`set -e` lets a failure in front of `&&` pass.)
                Op::Next => return self.strict[i] && !chained,
                _ => return false,
            }
        }
        true
    }

    /// The part `k` runs only when `i` has worked. `if_worked`: `k` begins
    /// with `if ($?)`.
    fn waits(&self, i: usize, k: usize, if_worked: bool) -> bool {
        if !self.runs(i) {
            return false;
        }
        let mut chained = false;
        for (n, p) in self.parts[i..k].iter().enumerate() {
            match p.then {
                Op::And => chained = true,
                Op::Pipe if self.tells_behind_a_pipe(i) => {}
                Op::Next if if_worked && i + n + 1 == k => return true,
                Op::Next => return self.strict[i] && !self.inside[i] && !chained,
                _ => return false,
            }
        }
        chained
    }
}

/// How deep a part goes into a compound command of a POSIX shell, or out of it.
fn nesting(text: &str) -> i32 {
    let mut n = 0;
    for w in text.split_whitespace() {
        match w {
            "if" | "while" | "until" | "for" | "case" | "select" => return n + 1,
            "fi" | "done" | "esac" => n -= 1,
            "then" | "do" | "else" | "elif" | "!" | "{" | "time" => {}
            _ => break,
        }
    }
    n
}

/// `set -e`, `set -euo pipefail`, and `set +e`, which takes it back.
fn errexit(text: &str) -> Option<bool> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.first() != Some(&"set") {
        return None;
    }
    let sets = |sign: char| {
        let letters = |w: &str| w.strip_prefix(sign).filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphabetic())).map(str::to_string);
        words.iter().any(|w| letters(w).is_some_and(|l| l.contains('e'))) || words.windows(2).any(|w| letters(w[0]).is_some_and(|l| l.ends_with('o')) && w[1] == "errexit")
    };
    if sets('-') {
        Some(true)
    } else {
        sets('+').then_some(false)
    }
}

/// Without the words of a compound command in front (`then git commit`).
fn bare(text: &str, d: Dialect) -> &str {
    let mut t = text.trim();
    while let Some(rest) = ["then", "do", "else", "elif", "if", "while", "until"].iter().filter(|_| d == Dialect::Posix).find_map(|k| t.strip_prefix(k).filter(|r| r.starts_with(char::is_whitespace))) {
        t = rest.trim_start();
    }
    t
}

/// What stands in `( … )` or `{ … }` when the part is nothing else (but
/// redirections behind it).
fn group(text: &str, d: Dialect) -> Option<String> {
    static REDIRECTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\s*[\d&*]?>>?\s*(?:&\d|[^\s;|&]+))*\s*$").expect("redirections"));
    let c: Vec<char> = text.chars().collect();
    if !matches!(c.first(), Some('(' | '{')) {
        return None;
    }
    let end = behind(&c, 0, d).min(c.len());
    let rest: String = c[end..].iter().collect();
    (end > 1 && REDIRECTS.is_match(&rest)).then(|| c[1..end - 1].iter().collect())
}

/// The lines inside the blocks of a PowerShell statement (`if (…) { … } else
/// { … }`), each with whether it runs only after success.
fn blocks(text: &str) -> Vec<(String, bool)> {
    static WORKED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^if\s*\(\s*(?:\$\?|\$LASTEXITCODE\s+-eq\s+0|0\s+-eq\s+\$LASTEXITCODE)\s*\)\s*$").expect("condition"));
    let c: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        i = match c[i] {
            '{' => {
                let end = behind(&c, i, Dialect::PowerShell).min(c.len());
                let head: String = c[..i].iter().collect();
                out.push((c[i + 1..(end - 1).max(i + 1)].iter().collect(), WORKED.is_match(head.trim())));
                end
            }
            '(' | '\'' | '"' => behind(&c, i, Dialect::PowerShell),
            '`' => i + 2,
            _ => i + 1,
        };
    }
    out
}

/// Where the shell stands when it comes to byte `at` of the line.
fn folder_at(text: &str, at: usize, d: Dialect, cwd: Option<&Path>) -> Option<PathBuf> {
    static MOVES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:cd|chdir|pushd|popd|sl|set-location|push-location|pop-location)\b").expect("moves"));
    let ahead = text.get(..at).unwrap_or("");
    if !MOVES.is_match(ahead) {
        return cwd.map(Path::to_path_buf);
    }
    command_risk::placed(ahead, d, cwd).1.or_else(|| cwd.map(Path::to_path_buf))
}

/// Without what only stands in front of a program: `CI=1`, `env`, `time`,
/// `timeout 300`, `$log =`.
fn unwrapped(text: &str, d: Dialect) -> String {
    static KEPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$[\w:]+\s*=\s*").expect("assignment"));
    let mut t = text.trim();
    if d == Dialect::Cmd {
        return t.to_string();
    }
    if d == Dialect::PowerShell {
        t = KEPT.find(t).map(|m| &t[m.end()..]).filter(|r| r.starts_with(|c: char| c.is_alphabetic() || matches!(c, '&' | '.'))).unwrap_or(t);
    }
    loop {
        let (word, rest) = t.split_once(char::is_whitespace).unwrap_or((t, ""));
        let rest = rest.trim_start();
        let assigns = d == Dialect::Posix && word.split_once('=').is_some_and(|(n, v)| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !v.contains(['(', '`']) && v.matches(['"', '\'']).count() % 2 == 0);
        // Options, and for `timeout` the time.
        let skip = match word {
            _ if assigns => 0,
            "env" | "cross-env" | "time" | "command" | "exec" | "winpty" | "nohup" | "sudo" => 0,
            "timeout" | "nice" if d == Dialect::Posix => rest.split_whitespace().take_while(|w| w.starts_with('-') || w.starts_with(|c: char| c.is_ascii_digit())).count(),
            _ => return t.to_string(),
        };
        if rest.is_empty() {
            return t.to_string();
        }
        t = rest;
        for _ in 0..skip {
            t = t.split_once(char::is_whitespace).map_or("", |(_, r)| r).trim_start();
        }
    }
}

/// The program a part starts with, as the shell runs it; not one in brackets
/// or a block of it.
fn head_run(text: &str, d: Dialect, cwd: Option<&Path>) -> Option<Run> {
    let mut t = text.trim_start();
    if d == Dialect::PowerShell {
        t = t.strip_prefix('&').unwrap_or(t).trim_start();
    }
    let word: String = match t.chars().next()? {
        q @ ('"' | '\'') => t[1..].split(q).next().unwrap_or("").to_string(),
        _ => t.chars().take_while(|c| !c.is_whitespace() && !"(){};|&<>".contains(*c)).collect(),
    };
    if word.is_empty() {
        return None;
    }
    let same = |r: &Run| r.head.text == word || d == Dialect::Posix && r.head.text.replace('\\', "") == word.replace('\\', "");
    command_risk::runs(text, d, cwd).into_iter().find(same)
}

/// The line a command hands to a shell it starts: `bash -c "…"`.
fn inner_line(text: &str, d: Dialect, cwd: Option<&Path>) -> Option<(String, Shell)> {
    let text = unwrapped(text, d);
    let r = head_run(&text, d, cwd)?;
    let after = |flags: &[&str]| {
        let at = r.args.iter().position(|w| !w.quoted && flags.iter().any(|f| w.text.eq_ignore_ascii_case(f)))?;
        let rest: Vec<&str> = r.args[at + 1..].iter().map(|w| w.text.as_str()).collect();
        (!rest.is_empty()).then(|| rest.join(" "))
    };
    let (inner, to) = match r.program.as_str() {
        "bash" | "sh" | "zsh" | "dash" => (after(&["-c", "-lc", "-ic", "-lic", "-ec", "-euc"])?, Dialect::Posix),
        "cmd" => (after(&["/c", "/k", "//c"])?, Dialect::Cmd),
        "powershell" | "pwsh" => (after(&["-command", "-c"])?, Dialect::PowerShell),
        "invoke-expression" | "eval" => (r.args.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" "), d),
        _ => return None,
    };
    let sh = Shell::inner(&text, to);
    Some((inner, sh))
}

// ----------------------------------------------------------- what has passed

/// One command of a line.
#[derive(Debug, Clone)]
pub(super) struct Step {
    pub text: String,
    d: Dialect,
    /// The folder it runs in.
    pub folder: Option<PathBuf>,
    /// It has worked, or what comes after it (the good end of the line, a
    /// commit) would not have come.
    pub sure: bool,
    /// It reads what the step before it prints.
    piped: bool,
}

/// Every command of a line, those in brackets and inner shells too, each with
/// whether it has surely worked when the line ended with 0.
pub(super) fn steps(text: &str, d: Dialect, cwd: Option<&Path>) -> Vec<Step> {
    let text = as_run(text, d);
    let mut out = Vec::new();
    spread_line(&text, Shell::of(&text, d), cwd, true, 0, &mut out);
    out
}

fn spread_line(text: &str, sh: Shell, cwd: Option<&Path>, sure: bool, level: usize, out: &mut Vec<Step>) {
    let line = Line::new(text, sh);
    for i in 0..line.parts.len() {
        line.spread(text, i, cwd, sure && line.passed(i), level, out);
    }
}

fn spread(text: &str, sh: Shell, folder: Option<PathBuf>, sure: bool, level: usize, out: &mut Vec<Step>) {
    let text = bare(text, sh.d);
    if level < DEEPEST {
        if let Some((inner, sh)) = group(text, sh.d).map(|t| (t, sh)).or_else(|| inner_line(text, sh.d, folder.as_deref())) {
            return spread_line(&inner, sh, folder.as_deref(), sure, level + 1, out);
        }
    }
    out.push(Step { text: text.to_string(), d: sh.d, folder, sure: sure && !text.starts_with('!'), piped: false });
}

/// Words that keep a check from checking, or from saying what it found.
const IDLE: &[&str] = &["--help", "--version", "--dry-run", "--list", "--listtests", "--list-tests", "--collect-only", "--co", "--no-run", "--if-present", "--exit-zero", "--init", "--watch", "--watchall", "--print-config", "--show-config", "--setup-only", "--setup-plan"];

/// Interpreters whose first argument may be a script of tests.
fn runs_test_script(r: &Run) -> bool {
    matches!(r.program.as_str(), "python" | "python3" | "py" | "node" | "ruby" | "php" | "tsx" | "ts-node" | "bun" | "deno")
        && r.args.iter().find(|w| !w.text.starts_with('-') && w.text != "run").is_some_and(|w| {
            let name = w.text.rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase();
            name.rsplit_once('.').is_some_and(|(stem, _)| check_commands::script(stem) == Some(true))
        })
}

/// What a wrapper runs: `uv run pytest`, `npx eslint .`, `python -m pytest`,
/// `docker compose exec web npm test`. Only the command itself: the words of
/// `uv run echo pytest` prove nothing.
fn wrapped(r: &Run) -> Option<String> {
    let behind = |words: &[&str]| r.args.iter().position(|a| words.contains(&a.text.as_str())).map(|i| i + 1);
    let docker = matches!(r.program.as_str(), "docker" | "podman" | "docker-compose");
    let mut i = match r.program.as_str() {
        "npx" | "pnpx" | "bunx" | "uvx" => 0,
        "uv" | "poetry" | "pipenv" | "pdm" | "hatch" | "rye" | "pixi" | "conda" | "mamba" | "bundle" => behind(&["run", "exec"])?,
        "npm" | "pnpm" | "yarn" | "bun" => behind(&["exec", "x", "dlx"])?,
        "python" | "python3" | "py" => behind(&["-m"])?,
        _ if docker => behind(&["exec", "run"])?,
        _ => return None,
    };
    // Its own options; some take a value.
    let valued: &[&str] = if docker {
        &["-e", "--env", "--env-file", "-w", "--workdir", "-u", "--user", "--name", "-v", "--volume", "--mount", "-p", "--publish", "--network", "--entrypoint", "--platform", "-l", "--label", "--index"]
    } else {
        &["--with", "--extra", "--group", "--python", "-p", "--package", "--project", "--directory", "--env-file", "--from", "-n", "--name", "--prefix"]
    };
    let options = |mut i: usize| {
        while let Some(a) = r.args.get(i).filter(|a| a.text.starts_with('-')) {
            i += 1 + usize::from(valued.contains(&a.text.as_str()));
        }
        i
    };
    i = options(i);
    if docker {
        // The container or the service.
        i += 1;
    }
    (i < r.args.len()).then(|| said(&r.args[i..]))
}

/// Whether the command `text` runs `wanted`: a command of a rule, or the
/// tests ("").
fn is_step(text: &str, d: Dialect, wanted: &str, folder: Option<&Path>) -> bool {
    let text = unwrapped(bare(text, d), d);
    let Some(first) = head_run(&text, d, None) else { return false };
    let low = wanted.to_ascii_lowercase();
    if first.args.iter().map(|w| w.text.to_ascii_lowercase()).any(|t| IDLE.contains(&t.as_str()) && !low.contains(&t)) {
        return false;
    }
    is_run(&text, &first, wanted, folder) || wrapped(&first).is_some_and(|inner| is_step(&inner, d, wanted, folder))
}

fn is_run(text: &str, first: &Run, wanted: &str, folder: Option<&Path>) -> bool {
    if wanted.is_empty() {
        // (npm's "no test specified" is no test.)
        let scripts = package_lines(first, folder);
        return (check_commands::checks_in(text).iter().any(|k| k.tests) || runs_test_script(first)) && (scripts.is_empty() || !scripts.iter().all(|s| only_talks(s)));
    }
    // What may be anything has not been shown to be the check: `& $tool`,
    // `python $f`, an alias made on the spot.
    if first.dynamic || actions::gives_alias(first, "") {
        return false;
    }
    // `./check.sh` is `check.sh`.
    let plain = |t: &str| t.strip_prefix("./").or_else(|| t.strip_prefix(".\\")).unwrap_or(t).to_string();
    let mut run = first.clone();
    run.args.iter_mut().for_each(|w| (w.text, w.dynamic) = (plain(&w.text), false));
    run_matches(&run, &wanted.split_whitespace().map(plain).collect::<Vec<_>>().join(" "))
}

/// A rule may name several commands in one: `npm run lint && npm test`.
pub(super) fn steps_of(wanted: &str) -> Vec<String> {
    let list: Vec<String> = parts(wanted, Dialect::Posix).into_iter().map(|p| p.text).collect();
    if list.is_empty() { vec![wanted.trim().to_string()] } else { list }
}

impl Step {
    pub fn is(&self, wanted: &str) -> bool {
        is_step(&self.text, self.d, wanted, self.folder.as_deref())
    }

    /// The folder it looks at: `npm --prefix web test`, `make -C lib`.
    pub fn place(&self) -> Option<PathBuf> {
        let base = self.folder.clone()?;
        let Some(r) = head_run(&unwrapped(&self.text, self.d), self.d, None) else { return Some(base) };
        let value = |names: &[&str]| {
            r.args.iter().enumerate().find_map(|(i, w)| names.iter().find_map(|n| if w.text == *n { r.args.get(i + 1).map(|v| v.text.clone()) } else { w.text.strip_prefix(&format!("{n}=")).map(str::to_string) }))
        };
        let to = match r.program.as_str() {
            "npm" | "pnpm" | "yarn" | "bun" => value(&["--prefix", "-C", "--dir", "--cwd"]),
            "make" | "gmake" | "nmake" | "ninja" => value(&["-C", "--directory"]),
            "cargo" => value(&["--manifest-path"]).and_then(|m| Path::new(&m).parent().map(|p| p.to_string_lossy().into_owned())),
            _ => None,
        };
        Some(to.map_or(base.clone(), |t| base.join(t)))
    }
}

/// Whether a command line that ended with 0 has run `pattern` well ("" stands
/// for the tests).
pub fn runs_command(text: &str, pattern: &str) -> bool {
    let list = steps(text, actions::dialect_of(text, None), None);
    steps_of(pattern).iter().all(|w| list.iter().any(|s| s.sure && s.is(w)))
}

// ------------------------------------------------------------------ commits

/// A commit a call makes, and everything that runs in front of it.
struct Commit {
    /// The folder git works in.
    folder: PathBuf,
    /// `sure`: the commit runs only when it worked.
    ahead: Vec<Step>,
    /// See [`Waiting::by`].
    by: String,
}

/// What a commit still waits for.
#[derive(Debug, Clone)]
pub struct Waiting {
    /// The rule's name.
    pub rule: String,
    /// The owner's sentence.
    pub item: Item,
    /// The command that has to have passed; "" for the tests.
    pub step: String,
    /// The folder of the commit.
    pub folder: PathBuf,
    /// What the same call changes in front of the commit: no earlier run has
    /// seen that. `None`: an earlier run counts.
    pub changed_by: Option<String>,
    /// That stands behind another commit of the same call.
    pub again: bool,
    /// What makes the commit, or pushes: `git commit`, `git cherry-pick`, `npm version`.
    pub by: String,
}

impl Waiting {
    /// What has to wait: the commit, or the push.
    pub fn does(&self) -> &'static str {
        if matches!(self.item.check, Check::BeforePush(_)) { "push" } else { "commit" }
    }
}

/// Looks for commits, or for pushes, in what a call runs.
struct Seeker<'a> {
    push: bool,
    /// What the rules want to run: never taken for a commit, and nothing that
    /// changes files.
    wanted: &'a [String],
    found: Vec<Commit>,
}

/// The checks a commit has to wait for, when this call makes one, and which
/// the call does not run itself in front of it.
pub fn before_commit(rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope) -> Vec<Waiting> {
    let mut out = before(rules, name, args, scope, false);
    out.extend(before(rules, name, args, scope, true));
    out
}

fn before(rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope, push: bool) -> Vec<Waiting> {
    let waits: Vec<(String, Item, String)> = rules
        .iter()
        .enumerate()
        .flat_map(|(i, r)| r.items().into_iter().map(move |it| (r.label(i + 1), it)))
        .filter_map(|(rule, it)| match &it.check {
            Check::BeforeCommit(c) if !push => Some((rule, it.clone(), c.clone())),
            Check::BeforePush(c) if push => Some((rule, it.clone(), c.clone())),
            _ => None,
        })
        .collect();
    if waits.is_empty() {
        return Vec::new();
    }
    let (name, args) = actions::unwrapped(name, args);
    let project = PathBuf::from(&scope.project_path);
    let wanted: Vec<String> = rules.iter().flat_map(Rule::items).filter_map(|it| if let Check::BeforeCommit(c) | Check::BeforePush(c) | Check::BeforeEnd(c) = it.check { Some(c) } else { None }).flat_map(|c| steps_of(&c)).collect();
    let mut seek = Seeker { push, wanted: &wanted, found: Vec::new() };
    let what = if push { "push" } else { "commit" };
    for c in actions::commands_of(&name, &args, scope) {
        let text = as_run(&c.text, c.dialect).into_owned();
        seek.line(&text, Shell::of(&text, c.dialect), c.cwd.as_deref(), &[], 0);
    }
    // A Git server's own tool. (Pushover's sends a message, and a database commits, too:
    // the word in the name is not enough.)
    let looks = |w: &str| ["get", "list", "show", "search", "read", "view", "find", "commits"].contains(&w);
    let of_git = || actions::is_of_git(&name) || ["repo", "repository", "repo_path", "branch"].iter().any(|k| args.get(*k).is_some());
    let commits = || name.contains(what) && of_git() && !name.split('_').any(looks) || actions::as_git(&name, &args).is_some_and(|(t, _)| t.contains(&format!("git {what}")));
    if name.starts_with("mcp_") && commits() {
        let given = ["repo_path", "path", "cwd", "directory", "repo"].iter().find_map(|k| args.get(*k).and_then(Value::as_str)).map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir());
        seek.found.push(Commit { folder: given.unwrap_or(project), ahead: Vec::new(), by: format!("git {what}") });
    }
    let mut out: Vec<Waiting> = Vec::new();
    for (n, commit) in seek.found.iter().enumerate() {
        let root = crate::coding::project::git_root(&commit.folder).unwrap_or_else(|| commit.folder.clone());
        let keeps: Vec<bool> = (0..commit.ahead.len()).map(|k| leaves_alone(&commit.ahead, k, &root, &wanted)).collect();
        for (rule, item, line) in &waits {
            for step in steps_of(line) {
                // Run in front of it, with nothing in between that changes files.
                let from = keeps.iter().rposition(|k| !k).unwrap_or(0);
                if commit.ahead[from.min(commit.ahead.len())..].iter().any(|s| s.sure && s.is(&step)) {
                    continue;
                }
                let again = seek.found[..n].iter().any(|c| c.folder == commit.folder);
                let changed = if again { keeps.iter().rposition(|k| !k) } else { keeps.iter().position(|k| !k) };
                let changed_by: Option<String> = changed.map(|i| commit.ahead[i].text.chars().take(120).collect());
                // The second commit of a line waits with the first one, but the run that
                // holds for that has not seen what was changed between them.
                if let Some(w) = out.iter_mut().find(|w| w.step == step && w.folder == commit.folder && w.rule == *rule) {
                    if w.changed_by.is_none() && changed_by.is_some() {
                        (w.changed_by, w.again) = (changed_by, again);
                    }
                    continue;
                }
                let again = again && changed_by.is_some();
                out.push(Waiting { rule: rule.clone(), item: item.clone(), step, folder: commit.folder.clone(), changed_by, again, by: commit.by.clone() });
            }
        }
    }
    out
}

/// `subprocess.run(["git", "commit", …])`, `execSync("git commit …")` in a
/// script of another language; not a text that only speaks of it.
fn calls_git(script: &str, push: bool) -> bool {
    static CALLS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        ["commit(?:-tree)?|cherry-pick|revert|am|merge", r"(?:(?:subtree|lfs)\s+)?push|send-pack"].map(|words| {
            Regex::new(&format!(r#"(?i)['"]git(?:\.exe)?['"]\s*,\s*(?:\[\s*)?(?:['"][^'"]*['"]\s*,\s*){{0,4}}['"](?:{words})['"]|(?:system|popen|run|call|exec\w*|spawn\w*|check_\w+|shell|command|sh)\s*\(?\s*[rfb]?['"`]+\s*git\s+(?:-\S+\s+(?:\S+\s+)?)*(?:{words})(?:[^\w-]|$)"#)).expect("calls")
        })
    });
    CALLS[usize::from(push)].find_iter(script).any(|m| {
        let word = m.as_str().trim_end_matches(|c: char| !c.is_alphanumeric());
        push || word.ends_with("commit") || word.ends_with("commit-tree") || !takes_back(script[m.end()..].split([')', '\n']).next().unwrap_or(""))
    })
}

/// The same in a text that is handed on as it stands: `echo 'git push' | sh`.
fn names_git(text: &str, push: bool) -> bool {
    let text = actions::loose(text);
    let names = |list: &[&str]| list.iter().any(|w| actions::command_matches(&text, w));
    if push {
        return names(&["git push", "git send-pack", "git subtree push", "git lfs push"]);
    }
    names(&["git commit"]) || names(&["git cherry-pick", "git revert", "git am"]) && !takes_back(&text)
}

/// Whether what stands behind `git revert` or `git merge` keeps it from making a
/// commit: it only changes the files, or gives a step up.
fn takes_back(rest: &str) -> bool {
    rest.split(|c: char| !c.is_alphanumeric() && c != '-').any(|w| matches!(w, "-n" | "--no-commit" | "--abort" | "--quit" | "--skip" | "--squash" | "--ff-only"))
}

impl Seeker<'_> {
    /// Finds the commits a line makes, also in brackets, inner shells and the
    /// scripts it runs, each with everything in front of it.
    fn line(&mut self, text: &str, sh: Shell, cwd: Option<&Path>, ahead: &[Step], level: usize) {
        if level > DEEPEST {
            return;
        }
        let line = Line::new(text, sh);
        for (k, p) in line.parts.iter().enumerate() {
            let folder = folder_at(text, p.at, sh.d, cwd);
            let part = bare(&p.text, sh.d).trim_start_matches(['!', ' ']);
            let before = |if_worked: bool| {
                let mut out = ahead.to_vec();
                for i in 0..k {
                    line.spread(text, i, cwd, line.waits(i, k, if_worked), level + 1, &mut out);
                }
                out
            };
            if let Some((inner, sh)) = group(part, sh.d).map(|t| (t, sh)).or_else(|| inner_line(part, sh.d, folder.as_deref())) {
                self.line(&inner, sh, folder.as_deref(), &before(false), level + 1);
                continue;
            }
            let inner = if sh.d == Dialect::PowerShell { blocks(part) } else { Vec::new() };
            for (block, worked) in &inner {
                self.line(block, sh, folder.as_deref(), &before(*worked), level + 1);
            }
            if self.wanted.iter().any(|w| is_step(part, sh.d, w, folder.as_deref())) {
                continue;
            }
            let text = unwrapped(part, sh.d);
            let head = head_run(&text, sh.d, folder.as_deref());
            // (What stands in blocks was read above.)
            let runs: Vec<Run> = if inner.is_empty() { command_risk::runs(&text, sh.d, folder.as_deref()) } else { head.iter().cloned().collect() };
            let base = folder.clone().unwrap_or_default();
            let place = |r: &Run| r.args.windows(2).filter(|w| w[0].text == "-C").fold(r.cwd.clone().unwrap_or_else(|| base.clone()), |at, w| at.join(&w[1].text));
            let push = self.push;
            // The folder of the package a manager is sent to.
            let package = || Step { text: text.clone(), d: sh.d, folder: folder.clone(), sure: false, piped: false }.place();
            if let Some(r) = runs.iter().find(|r| if push { pushes(r, &place(r)) } else { commits(r, &place(r), &|| before(false)) }) {
                let mut ahead = before(false);
                // npm runs `preversion` first, and commits only when that went well.
                if sets_version(r) {
                    let dir = package();
                    let first = around_version(r, dir.as_deref()).into_iter().find(|(name, _)| *name == "preversion");
                    first.into_iter().for_each(|(_, t)| spread_line(&t, Shell { d: Dialect::Posix, pipes: false }, dir.as_deref(), true, level + 1, &mut ahead));
                }
                self.found.push(Commit { folder: place(r), ahead, by: called(r) });
                continue;
            }
            let by = format!("git {}", if push { "push" } else { "commit" });
            let program = head.as_ref().map_or("", |r| r.program.as_str());
            let shell = matches!(program, "bash" | "sh" | "zsh" | "dash");
            if shell && !p.fed.is_empty() {
                self.line(&p.fed, Shell::inner(&p.fed, Dialect::Posix), folder.as_deref(), &before(false), level + 1);
            }
            // Handed to another program as words: `echo 'git commit' | sh`,
            // `python - <<EOF`, `python -c "…"`, `xargs git commit`.
            let says = |t: &str| calls_git(t, push) || names_git(t, push);
            let fed_by = k.checked_sub(1).map(|i| &line.parts[i]).filter(|q| q.then == Op::Pipe);
            let piped = (shell || matches!(program, "xargs" | "invoke-expression" | "powershell" | "pwsh" | "cmd")) && fed_by.is_some_and(|q| says(&q.text) || says(&q.fed));
            let writes = matches!(program, "cat" | "get-content" | "tee" | "tee-object");
            // (A program that only prints the words commits nothing.)
            let code = |r: &Run, t: &str| INTERPRETERS.contains(&r.program.as_str()) && !t.contains('`');
            let handed = runs.iter().filter_map(|r| handed_on(r).map(|t| (r, t))).any(|(r, t)| if code(r, &t) { calls_git(&t, push) } else { says(&t) }) || !shell && !writes && calls_git(&p.fed, push);
            if piped || handed {
                self.found.push(Commit { folder: base, ahead: before(false), by });
                continue;
            }
            for (script, d) in scripts_of(&runs, folder.as_deref()) {
                match d {
                    Some(d) => self.line(&as_run(&script, d), Shell::inner(&script, d), folder.as_deref(), &before(false), level + 1),
                    None if calls_git(&script, push) => self.found.push(Commit { folder: base.clone(), ahead: before(false), by: by.clone() }),
                    None => {}
                }
            }
            // Only scripts with one of these words in them are read.
            const PUSH: &[&str] = &["push", "send-pack", " create", "release", "version"];
            const COMMIT: &[&str] = &["commit", "cherry-pick", "revert", "git am", "merge", "rebase", "release", "version"];
            let tell = if push { PUSH } else { COMMIT };
            for r in &runs {
                let scripts = if sets_version(r) { around_version(r, package().as_deref()).into_iter().map(|(_, t)| t).collect() } else { package_lines(r, folder.as_deref()) };
                if scripts.iter().any(|s| tell.iter().any(|w| s.contains(w))) {
                    self.line(&scripts.join(" && "), Shell { d: Dialect::Posix, pipes: false }, folder.as_deref(), &before(false), level + 1);
                }
            }
        }
    }
}

/// A name given on the line itself: `git -c alias.cp=cherry-pick cp`.
fn named_here(r: &Run, words: &[&str]) -> bool {
    r.args.iter().filter(|a| a.text.to_ascii_lowercase().starts_with("alias.")).filter_map(|a| a.text.split_once('=')).any(|(_, v)| words.iter().any(|w| v.contains(w)))
}

/// Whether this command makes a commit, by whatever name, also under an alias.
/// `ahead`: what runs in front of it.
pub(super) fn commits(r: &Run, folder: &Path, ahead: &dyn Fn() -> Vec<Step>) -> bool {
    let has = |o: &[&str]| r.args.iter().any(|a| o.contains(&a.text.as_str()));
    if r.program != "git" {
        return commits_itself(r, Some(folder));
    }
    if has(&["--dry-run", "--help", "-h"]) {
        return false;
    }
    if named_here(r, &["commit", "cherry-pick", "revert"]) {
        return true;
    }
    let Some(first) = first_word(&r.args) else { return false };
    let mut args: Vec<String> = r.args[first..].iter().map(|a| a.text.clone()).collect();
    const KNOWN: &[&str] = &[
        "add", "am", "apply", "archive", "bisect", "blame", "branch", "bundle", "cat-file", "checkout", "cherry", "cherry-pick", "clean", "clone", "commit", "commit-tree", "config", "describe", "diff", "fetch", "format-patch", "fsck", "gc", "grep", "help", "init", "lfs", "log", "ls-files", "ls-remote",
        "ls-tree", "merge", "merge-base", "mv", "notes", "pull", "push", "range-diff", "rebase", "reflog", "remote", "reset", "restore", "rev-list", "rev-parse", "revert", "rm", "shortlog", "show", "sparse-checkout", "stash", "status", "submodule", "switch", "tag", "worktree",
    ];
    if !KNOWN.contains(&args[0].as_str()) {
        let Some(a) = alias(folder, &args[0]) else { return false };
        if let Some(shell) = a.strip_prefix('!') {
            return names_git(shell, false);
        }
        args = a.split_whitespace().map(str::to_string).chain(args.into_iter().skip(1)).collect();
    }
    makes_commit(&args, folder, ahead)
}

/// Whether a program besides Git makes a commit by itself, as those do that give a
/// package its next number. `folder`: where it works, as far as that is known.
pub(super) fn commits_itself(r: &Run, folder: Option<&Path>) -> bool {
    let has = |o: &[&str]| r.args.iter().any(|a| o.contains(&a.text.as_str()));
    let begins = |o: &str| r.args.iter().any(|a| a.text.starts_with(o));
    let named = |w: &str| r.args.iter().find(|a| !a.text.starts_with('-')).is_some_and(|a| a.text == w);
    let in_git = |d: &Path| crate::coding::project::git_root(d).is_some();
    if has(&["--help", "-h"]) {
        return false;
    }
    let by_itself = match r.program.as_str() {
        // It looks for the repository right beside its package.json, and nowhere above.
        "npm" | "pnpm" => {
            let to = r.args.windows(2).find(|w| matches!(w[0].text.as_str(), "--prefix" | "-C" | "--dir")).map(|w| w[1].text.as_str());
            let package = |d: &Path| d.ancestors().find(|a| a.join("package.json").is_file()).unwrap_or(d).join(".git").exists();
            let one_of_many = r.program == "npm" && (has(&["-w", "-ws"]) || begins("--workspace"));
            return sets_version(r) && !one_of_many && !has(&["--no-git-tag-version", "--git-tag-version=false"]) && folder.is_none_or(|d| package(&to.map_or_else(|| d.to_path_buf(), |t| d.join(t))));
        }
        // (A yarn with a `.yarnrc.yml` only writes the number down.)
        "yarn" | "bun" => sets_version(r) && !has(&["--no-git-tag-version", "--git-tag-version=false"]) && !(r.program == "yarn" && folder.and_then(crate::coding::project::git_root).is_some_and(|root| root.join(".yarnrc.yml").is_file())),
        "cargo" => return released(r).is_some_and(|step| matches!(step, "" | "commit")),
        "lerna" => named("version") && !has(&["--no-git-tag-version"]),
        "standard-version" | "commit-and-tag-version" => !has(&["--dry-run"]) && !begins("--skip.commit"),
        "bump2version" | "bumpversion" | "bump-my-version" => {
            (r.program != "bump-my-version" || named("bump")) && !has(&["--dry-run", "-n", "--no-commit"]) && (has(&["--commit"]) || folder.is_some_and(bump_commits))
        }
        _ => false,
    };
    by_itself && folder.is_none_or(in_git)
}

/// Whether the settings of bump2version in `folder` have it commit.
fn bump_commits(folder: &Path) -> bool {
    [".bumpversion.cfg", "setup.cfg", ".bumpversion.toml", "pyproject.toml"].iter().filter_map(|f| std::fs::read_to_string(folder.join(f)).ok()).any(|t| {
        let mut its = false;
        t.lines().map(|l| l.trim().to_ascii_lowercase()).any(|l| {
            if l.starts_with('[') {
                its = l.starts_with("[bumpversion]") || l.starts_with("[tool.bumpversion]");
            }
            its && l.split_once('=').is_some_and(|(k, v)| k.trim() == "commit" && v.trim().starts_with("true"))
        })
    })
}

/// Whether Git makes a commit when it is given these words. A pull is let go:
/// what it brings was committed elsewhere.
fn makes_commit(args: &[String], folder: &Path, ahead: &dyn Fn() -> Vec<Step>) -> bool {
    let has = |o: &[&str]| args.iter().any(|a| o.contains(&a.as_str()));
    // `-n`, also in `-xn`. (Behind `-m`, `-S` and `-X` stands a value.)
    let only_files = || has(&["--no-commit"]) || args.iter().any(|a| a.strip_prefix('-').is_some_and(|l| !l.starts_with('-') && l.split(['m', 'S', 'X']).next().is_some_and(|l| l.contains('n'))));
    match args.first().map(String::as_str) {
        Some("commit" | "commit-tree") => true,
        Some("cherry-pick" | "revert") => !has(&["--abort", "--quit", "--skip"]) && !only_files(),
        // (Its `-n` leaves out hooks.)
        Some("am") => !has(&["--abort", "--quit", "--skip"]) && !args.iter().any(|a| a.starts_with("--show-current-patch")),
        Some("rebase") => has(&["--continue"]),
        Some("merge") => !has(&["--abort", "--quit", "--no-commit", "--squash", "--ff-only"]) && (has(&["--continue"]) || merges(&args[1..], folder, &ahead())),
        _ => false,
    }
}

/// Whether `git merge` with these words makes a commit of its own: not where the
/// branch only moves on to the other one, or holds all of it already.
fn merges(args: &[String], folder: &Path, ahead: &[Step]) -> bool {
    let mut named: Vec<&str> = Vec::new();
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        if matches!(a.as_str(), "-m" | "-F" | "-s" | "-X" | "--message" | "--file" | "--strategy" | "--strategy-option" | "--into-name") {
            rest.next();
        } else if !a.starts_with('-') {
            named.push(a);
        }
    }
    let other = match named[..] {
        [] => "@{u}",
        [one] => one,
        _ => return true,
    };
    // The branch the line has gone to by then. (What it fetches or commits first
    // Git cannot be asked about yet.)
    let mut on = "HEAD".to_string();
    for r in ahead.iter().filter_map(|s| head_run(&unwrapped(&s.text, s.d), s.d, None)).filter(|r| r.program == "git") {
        let new = r.args.iter().any(|a| matches!(a.text.as_str(), "-b" | "-c" | "--create"));
        match &git_words(&r).iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["checkout" | "switch", _] if new => {}
            ["checkout" | "switch", b] => on = b.to_string(),
            ["add" | "status" | "diff" | "log" | "show" | "branch" | "stash" | "config" | "remote" | "rev-parse", ..] => {}
            _ => return true,
        }
    }
    let moves_on = !args.iter().any(|a| a == "--no-ff") && actions::lies_behind(folder, &on, other);
    !moves_on && !actions::lies_behind(folder, other, &on)
}

/// `npm version patch`: a new number for the package, which npm commits as well.
/// `npm version` alone only shows what there is.
fn sets_version(r: &Run) -> bool {
    const VALUED: &[&str] = &["--prefix", "-C", "--dir", "--cwd", "--workspace", "--filter", "-F", "--registry", "--loglevel", "--preid", "-m", "--message"];
    let valued = |a: &str| VALUED.contains(&a) || a == "-w" && r.program == "npm";
    let words: Vec<&str> = r.args.iter().enumerate().filter(|(i, a)| !a.text.starts_with('-') && !(*i > 0 && valued(&r.args[*i - 1].text))).map(|(_, a)| a.text.as_str()).collect();
    let by_option = || r.args.iter().any(|a| ["--major", "--minor", "--patch", "--pre"].iter().any(|o| a.text.starts_with(o)));
    match (r.program.as_str(), &words[..]) {
        ("npm" | "pnpm" | "yarn", ["version", _, ..]) | ("bun", ["pm", "version", _, ..]) => true,
        ("yarn", ["version"]) => by_option(),
        _ => false,
    }
}

/// What npm runs around a new version, by name: `preversion` in front of the
/// commit, `postversion` behind it.
fn around_version(r: &Run, dir: Option<&Path>) -> Vec<(&'static str, String)> {
    let silent = r.args.iter().any(|a| a.text == "--ignore-scripts");
    let Some(v) = dir.filter(|_| !silent).and_then(package_json) else { return Vec::new() };
    ["preversion", "version", "postversion"].into_iter().filter_map(|k| v["scripts"][k].as_str().map(|t| (k, t.to_string()))).collect()
}

/// What `cargo release` does: one of its steps, "" for all of them. Without `-x`
/// it only tells what it would do.
fn released(r: &Run) -> Option<&str> {
    const STEPS: &[&str] = &["changes", "version", "replace", "hook", "commit", "publish", "owner", "tag", "push", "config"];
    let acts = r.args.iter().any(|a| matches!(a.text.as_str(), "-x" | "--execute"));
    let mut words = r.args.iter().map(|a| a.text.as_str()).filter(|t| !t.starts_with(['-', '+']));
    (r.program == "cargo" && acts && words.next() == Some("release")).then(|| words.next().filter(|w| STEPS.contains(w)).unwrap_or(""))
}

/// The command that commits or pushes, as it is told: `git cherry-pick`.
fn called(r: &Run) -> String {
    if sets_version(r) {
        return format!("{} {}version", r.program, if r.program == "bun" { "pm " } else { "" });
    }
    let words = if r.program == "git" { git_words(r) } else { r.args.iter().map(|a| a.text.clone()).filter(|t| !t.starts_with('-')).collect() };
    let two = matches!(r.program.as_str(), "gh" | "glab") || words.first().is_some_and(|w| matches!(w.as_str(), "subtree" | "lfs"));
    format!("{} {}", r.program, words.into_iter().take(if two { 2 } else { 1 }).collect::<Vec<_>>().join(" ")).trim_end().to_string()
}

/// Whether this command sends commits to the server.
pub(super) fn pushes(r: &Run, folder: &Path) -> bool {
    let has = |o: &[&str]| r.args.iter().any(|a| o.contains(&a.text.as_str()));
    let named = |n: &[&str]| r.args.iter().filter(|a| !a.text.starts_with('-')).map(|a| a.text.as_str()).take(n.len()).eq(n.iter().copied());
    match r.program.as_str() {
        "git" => {}
        // A request to merge goes out with the branch it is about.
        "gh" => return named(&["pr", "create"]) || named(&["pr", "new"]) || named(&["repo", "create"]) && has(&["--push"]),
        "glab" => return (named(&["mr", "create"]) || named(&["mr", "new"])) && has(&["--push", "--fill", "-f"]),
        "cargo" => return released(r).is_some_and(|step| step == "push" || step.is_empty() && !has(&["--no-push"])),
        _ => return false,
    }
    if has(&["--dry-run", "--help", "-h"]) {
        return false;
    }
    if named_here(r, &["push"]) {
        return true;
    }
    let words = git_words(r);
    let Some(sub) = words.first() else { return false };
    match sub.as_str() {
        // (Its `-n` is a dry run.)
        "push" => !has(&["-n"]),
        "send-pack" => true,
        "stash" => false,
        // (`git subtree -P dist push origin x`)
        "subtree" | "lfs" => words.iter().skip(1).take(2).any(|w| w == "push"),
        _ => alias(folder, sub).is_some_and(|a| a.trim_start_matches('!').split_whitespace().any(|w| w == "push")),
    }
}

/// What `git <name>` stands for in the settings of the repository or the user.
fn alias(folder: &Path, name: &str) -> Option<String> {
    let repo = crate::coding::project::git_root(folder).map(|r| r.join(".git"));
    // A worktree keeps its settings with the repository it belongs to.
    let repo = repo.map(|g| match std::fs::read_to_string(&g) {
        Ok(t) => {
            let own = PathBuf::from(t.trim().trim_start_matches("gitdir:").trim());
            own.ancestors().find(|a| a.file_name().is_some_and(|n| n == ".git")).map(Path::to_path_buf).unwrap_or(own)
        }
        Err(_) => g,
    });
    let home = dirs::home_dir();
    let files = [repo.map(|g| g.join("config")), home.as_ref().map(|h| h.join(".gitconfig")), home.as_ref().map(|h| h.join(".config/git/config"))];
    files.into_iter().flatten().filter_map(|f| std::fs::read_to_string(f).ok()).find_map(|text| {
        let mut inside = false;
        text.lines().find_map(|l| {
            let l = l.trim();
            if l.starts_with('[') {
                inside = l.eq_ignore_ascii_case("[alias]");
                return None;
            }
            let (k, v) = l.split_once('=').filter(|_| inside)?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().trim_matches('"').to_string())
        })
    })
}

// --------------------------------------------------------- what changes files

/// Whether something behind step `i` of a line may change files: then what the
/// check has seen is not what is there when the line ends.
pub(super) fn changed_after(steps: &[Step], i: usize, root: &Path, wanted: &[String]) -> bool {
    (i + 1..steps.len()).any(|k| !leaves_alone(steps, k, root, wanted))
}

/// [`keeps_files`] for one step of a line. `npm test | tee out.txt` only keeps
/// what the check says.
fn leaves_alone(steps: &[Step], k: usize, root: &Path, wanted: &[String]) -> bool {
    let tee = |s: &Step| s.piped && head_run(&s.text, s.d, None).is_some_and(|r| matches!(r.program.as_str(), "tee" | "tee-object" | "out-file"));
    let from = (0..=k).rev().find(|i| !steps[*i].piped).unwrap_or(k);
    tee(&steps[k]) && wanted.iter().any(|w| steps[from].is(w)) || keeps_files(&steps[k], root, wanted, 0)
}

/// Whether the files of the repository at `root` stand after this command as
/// they did before it, as far as its words tell. Checks, `git add` and what
/// only looks change nothing; what nobody here knows may.
fn keeps_files(s: &Step, root: &Path, wanted: &[String], level: usize) -> bool {
    let text = unwrapped(&s.text, s.d);
    if command_risk::classify(&text, s.d, None) == Risk::ReadOnly {
        return true;
    }
    let base = s.folder.as_deref().unwrap_or(root);
    let runs = command_risk::runs(&text, s.d, Some(base));
    // A file it writes (`> log.txt`), unless that lies somewhere else.
    let elsewhere = |p: &Path| !crate::workspaces::path_is_within(root, p);
    if runs.iter().flat_map(|r| r.writes.iter().map(|w| r.cwd.as_deref().unwrap_or(base).join(crate::workspaces::native_path(w)))).any(|f| !elsewhere(&f)) {
        return false;
    }
    if wanted.iter().any(|w| is_step(&text, s.d, w, s.folder.as_deref())) {
        return true;
    }
    // `tee /tmp/out.log`, `rm -f /tmp/x`
    const WRITERS: &[&str] = &["tee", "tee-object", "out-file", "set-content", "add-content", "remove-item", "rm", "copy-item", "cp", "touch", "new-item"];
    let away = |r: &Run| WRITERS.contains(&r.program.as_str()) && {
        let touched = command_risk::touched_paths(&words_of(r), r.dialect, r.cwd.as_deref().or(Some(base)));
        !touched.is_empty() && touched.iter().all(|p| elsewhere(p))
    };
    !runs.is_empty() && level < DEEPEST && runs.iter().all(|r| away(r) || harmless(r, base, root, level))
}

/// One command that leaves the working tree alone.
fn harmless(r: &Run, base: &Path, root: &Path, level: usize) -> bool {
    let has = |words: &[&str]| r.args.iter().any(|a| words.contains(&a.text.as_str()));
    let fixes = r.args.iter().map(|a| a.text.to_ascii_lowercase()).any(|t| t.starts_with("--fix") || t.starts_with("--write") || matches!(t.as_str(), "-w" | "-i" | "--in-place" | "--update" | "-u"));
    let checks = |r: &Run| !check_commands::checks_in(&words_of(r)).is_empty();
    match r.program.as_str() {
        // `x=1`, `$env:CI = '1'`
        p if p.contains('=') || p.starts_with('$') && !r.dynamic => true,
        "set-location" | "cd" | "pushd" | "popd" | "push-location" | "pop-location" | "export" | "set" | "unset" | "setlocal" | "write-output" | "write-host" | "echo" | "printf" | "true" | ":" | "sleep" | "start-sleep" | "exit" | "chcp" | "wait" | "test" | "[" | "[[" | "mkdir" | "md" => true,
        // Settings and environments; any other script may do anything.
        "source" | "." => r.args.first().is_some_and(|a| {
            let name = a.text.rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase();
            name.starts_with(".env") || name.starts_with("activate") || name.ends_with("rc") || name.ends_with("profile")
        }),
        "git" => {
            let words = git_words(r);
            match words.first().map(String::as_str) {
                Some("add" | "stage" | "status" | "diff" | "log" | "show" | "branch" | "tag" | "config" | "remote" | "fetch" | "rev-parse" | "init" | "commit" | "push" | "ls-files" | "describe" | "notes") => true,
                Some("reset") => !has(&["--hard", "--merge", "--keep"]),
                Some("restore") => has(&["--staged", "-S"]) && !has(&["--worktree", "-W"]),
                Some("rm") => has(&["--cached"]),
                // A new branch from where it stands.
                Some("checkout") => has(&["-b", "-B"]) && words.len() <= 2,
                Some("switch") => has(&["-c", "-C", "--create"]) && words.len() <= 2,
                _ => false,
            }
        }
        // Linters and formatters that only look.
        "eslint" | "stylelint" | "tslint" | "oxlint" | "flake8" | "pylint" | "mypy" | "pyright" | "bandit" | "shellcheck" | "yamllint" | "markdownlint" | "hadolint" => !fixes,
        "prettier" | "black" | "isort" | "rustfmt" | "gofmt" => has(&["--check", "-c", "--list-different", "-l", "--check-only", "-d"]) && !fixes,
        "ruff" | "biome" | "dprint" => (has(&["check", "lint", "ci"]) || has(&["format", "fmt"]) && has(&["--check"])) && !fixes,
        "npx" | "pnpx" | "bunx" | "uvx" => r.args.iter().position(|a| !a.text.starts_with('-')).is_some_and(|i| {
            let inner = Run { program: command_risk::program_name(&r.args[i].text), head: r.args[i].clone(), args: r.args[i + 1..].to_vec(), ..r.clone() };
            checks(&inner) || harmless(&inner, base, root, level + 1)
        }),
        "npm" | "pnpm" | "yarn" | "bun" => {
            let scripts = package_lines(r, r.cwd.as_deref().or(Some(base)));
            let part = |p: Part| keeps_files(&Step { text: p.text, d: Dialect::Posix, folder: Some(base.to_path_buf()), sure: false, piped: false }, root, &[], level + 1);
            checks(r) || !scripts.is_empty() && scripts.iter().all(|s| parts(s, Dialect::Posix).into_iter().all(part))
        }
        _ => checks(r) || command_risk::classify(&words_of(r), r.dialect, None) == Risk::ReadOnly,
    }
}

/// A run as a command line again.
fn words_of(r: &Run) -> String {
    format!("{} {}", r.head.text, said(&r.args)).trim_end().to_string()
}

fn said(words: &[command_risk::Word]) -> String {
    words.iter().map(|w| if w.quoted || w.text.contains(' ') { format!("'{}'", w.text) } else { w.text.clone() }).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
#[path = "line_tests.rs"]
mod tests;
