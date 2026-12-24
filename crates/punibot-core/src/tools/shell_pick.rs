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
use std::sync::LazyLock;

use regex::Regex;

use crate::coding::command_risk::{self, Dialect};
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

pub(super) struct Lexed {
    pub(super) text: Vec<char>,
    zones: Vec<Zone>,
    /// Outermost double-quoted strings, with their quotes.
    strings: Vec<Range<usize>>,
    /// Quoted paths that end in a backslash (`"C:\new\"`): Bash would read
    /// `\"` and miss the end of the string.
    folders: Vec<Range<usize>>,
    /// Every quote and `$(` was closed.
    pub(super) whole: bool,
}

impl Lexed {
    pub(super) fn new(cmd: &str) -> Self {
        let text: Vec<char> = cmd.chars().collect();
        let mut l = Lexed { zones: vec![Zone::Code; text.len()], text, strings: Vec::new(), folders: Vec::new(), whole: true };
        l.read();
        l
    }

    fn at(&self, i: usize) -> Option<char> {
        self.text.get(i).copied()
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

    /// The tag of a heredoc whose `<<` stands at `i`, and where the tag ends;
    /// `None` when no later line closes it (`1 << 2`).
    fn tag(&self, i: usize) -> Option<(String, usize)> {
        let mut n = i + 2;
        n += usize::from(self.at(n) == Some('-'));
        while matches!(self.at(n), Some(' ' | '\t')) {
            n += 1;
        }
        let quote = self.at(n).filter(|q| matches!(q, '\'' | '"'));
        n += usize::from(quote.is_some());
        let from = n;
        while self.at(n).is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) {
            n += 1;
        }
        let tag: String = self.text[from..n].iter().collect();
        if tag.is_empty() || tag.starts_with(|c: char| c.is_ascii_digit()) || quote.is_some_and(|q| self.at(n) != Some(q)) {
            return None;
        }
        let rest: String = self.text[n..].iter().collect();
        rest.split('\n').skip(1).any(|line| line.trim() == tag).then_some((tag, n + usize::from(quote.is_some())))
    }

    fn read(&mut self) {
        // Open double quotes (`None`) and `$( )` with the depth of their parentheses.
        let mut open: Vec<Option<usize>> = Vec::new();
        let mut tags: Vec<String> = Vec::new();
        let mut string = 0;
        let mut i = 0;
        while let Some(c) = self.at(i) {
            if let Some(None) = open.last() {
                match c {
                    '"' => {
                        self.zones[i] = Zone::Quoted;
                        open.pop();
                        if open.is_empty() {
                            self.strings.push(string..i + 1);
                        }
                    }
                    '$' if self.at(i + 1) == Some('(') => {
                        self.zones[i] = Zone::Quoted;
                        i += 1;
                        open.push(Some(1));
                    }
                    '\\' => {
                        self.zones[i] = Zone::Quoted;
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
            let before = i.checked_sub(1).and_then(|b| self.at(b));
            match c {
                '\\' => {
                    match self.at(i + 1) {
                        Some('\n') if before.is_some_and(|b| b == ' ' || b == '\t') => self.zones[i..i + 2].fill(Zone::Join),
                        // The line break behind `cd C:\new\` still ends the command.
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
                    if open.is_empty() {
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
                '<' if self.at(i + 1) == Some('<') => {
                    if self.at(i + 2) == Some('<') {
                        i += 3;
                        continue;
                    }
                    if let Some((tag, end)) = self.tag(i) {
                        tags.push(tag);
                        i = end;
                        continue;
                    }
                    i += 1;
                }
                '\n' => {
                    for tag in tags.drain(..) {
                        while i + 1 < self.text.len() {
                            let end = (i + 1..self.text.len()).find(|n| self.text[*n] == '\n').unwrap_or(self.text.len());
                            let line: String = self.text[i + 1..end].iter().collect();
                            self.zones[i + 1..end].fill(Zone::Heredoc);
                            i = end;
                            if line.trim() == tag {
                                break;
                            }
                        }
                    }
                    // The line break behind the last tag is read again as code.
                    if self.at(i) == Some('\n') && i > 0 && self.zones[i - 1] == Zone::Heredoc {
                        i += 1;
                        continue;
                    }
                }
                '(' => {
                    if let Some(Some(depth)) = open.last_mut() {
                        *depth += 1;
                    }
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
        self.whole &= open.is_empty();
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
    /// It runs inside a word of another command: `$(…)`, `<(…)`.
    inner: bool,
}

/// The simple commands of blanked command text in their order, with words like
/// `then` and `NAME=value` in front taken off. A `$(…)` is a part of the word
/// it stands in, and what follows it belongs to the command around it.
fn parts(code: &[char]) -> Vec<Part> {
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
    let mut end = |cur: &mut Open, at: usize, inner: bool| {
        cur.words.extend(cur.from.take().map(|f| f..at));
        let skip = cur.words.iter().take_while(|w| matches!(text(w).as_str(), "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "time") || is_assignment(&text(w))).count();
        cur.words.drain(..skip.min(cur.words.len().saturating_sub(1)));
        if !cur.words.is_empty() {
            out.push(Part { words: std::mem::take(&mut cur.words), piped: cur.piped, inner });
        }
    };
    // `a |& b` is a pipe, `a || b` is none.
    let pipe = |i: usize| code.get(i) == Some(&'|') && code.get(i + 1) != Some(&'|') && (i == 0 || code[i - 1] != '|');
    let mut around: Vec<Open> = Vec::new();
    let mut cur = Open::default();
    for i in 0..=code.len() {
        let c = code.get(i).copied().unwrap_or('\n');
        let next = code.get(i + 1).copied().unwrap_or(' ');
        let before = i.checked_sub(1).map(|b| code[b]);
        // (In a string its `$` is hidden.)
        if c == '(' && matches!(before, Some('$' | HIDDEN | '<' | '>')) {
            around.push(std::mem::take(&mut cur));
            continue;
        }
        if c == ')' && cur.depth == 0 {
            if let Some(outer) = around.pop() {
                end(&mut cur, i, true);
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
            end(&mut cur, i, !around.is_empty());
            cur.piped = pipe(i) || c == '&' && i > 0 && pipe(i - 1);
        } else if c.is_whitespace() {
            cur.words.extend(cur.from.take().map(|f| f..i));
        } else {
            cur.from.get_or_insert(i);
        }
    }
    while let Some(mut outer) = around.pop() {
        end(&mut outer, code.len(), !around.is_empty());
    }
    out.sort_by_key(|p| p.words[0].start);
    out
}

/// The command a place belongs to: the last that began before it and is not
/// over by then.
fn owner(all: &[Part], at: usize) -> Option<&Part> {
    all.iter().rfind(|p| p.words[0].start <= at && (!p.inner || p.words.last().is_some_and(|w| at < w.end)))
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
fn is_cmdlet(word: &str) -> bool {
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
/// Bash otherwise.
const RENAMED: &[(&str, &str)] = &[("del", "rm"), ("erase", "rm"), ("copy", "cp"), ("move", "mv"), ("ren", "mv"), ("md", "mkdir"), ("rd", "rmdir")];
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
    if own_folder || renamed || exit_code || listing || all.iter().zip(&names).any(|(p, n)| n == "type" && p.words[1..].iter().any(|w| names_file(&l.slice(w)))) {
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

/// `type a.txt`, not `type python`.
fn names_file(word: &str) -> bool {
    word.contains(['.', '/', '\\'])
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

/// The command `cmd` turns into for its shell: what `command_risk` reads and
/// [`pick`] hands over. Doing it twice changes nothing.
pub fn as_run(cmd: &str, dialect: Dialect) -> Cow<'_, str> {
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| pattern(r#"(^|[\s'"=(,;])/([A-Za-z])/([\w.][^\s/'"]|[\w.]+/)"#));
    match dialect {
        // cmd.exe knows no `;` between commands: `del /q a; echo x` would
        // delete "echo" and "x" as well.
        Dialect::Cmd => {
            let l = Lexed::new(cmd);
            let code = l.code(true);
            let ends = |i: usize| code[i] == ';' && code.get(i + 1).is_some_and(|n| n.is_whitespace());
            if !(0..code.len()).any(ends) || code.contains(&'(') {
                return Cow::Borrowed(cmd);
            }
            Cow::Owned(edited(&l.text, (0..code.len()).filter(|i| ends(*i)).map(|i| (i..i + 1, " &".into())).collect()))
        }
        Dialect::PowerShell => {
            let inner = unwrapped(cmd).map(|w| w.script);
            let text = inner.map_or(Cow::Borrowed(cmd), Cow::Owned);
            // `> nul` is an error in 5.1.
            let text = if text.to_ascii_lowercase().contains("nul") {
                let l = Lexed::new(&text);
                let edits = to_nothing(&l, "$null");
                if edits.is_empty() { text } else { Cow::Owned(edited(&l.text, edits)) }
            } else {
                text
            };
            // /c/Users is a folder "c" on the current drive to PowerShell.
            if !DRIVE.is_match(&text) {
                return text;
            }
            Cow::Owned(DRIVE.replace_all(&text, |c: &regex::Captures| format!("{}{}:/{}", &c[1], c[2].to_ascii_uppercase(), &c[3])).into_owned())
        }
        Dialect::Posix => {
            // Something in it may be written for Windows.
            static MARKS: LazyLock<Regex> = LazyLock::new(|| {
                let names: Vec<&str> = NATIVE.iter().copied().chain(RENAMED.iter().map(|(w, _)| *w)).chain(["powershell", "pwsh", "type", "find", "activate"]).collect();
                pattern(&format!(r"(?i)\\|nul|/d|lastexitcode|\b(?:{})\b", names.join("|").replace('.', r"\.")))
            });
            if !MARKS.is_match(cmd) {
                return Cow::Borrowed(cmd);
            }
            let l = Lexed::new(cmd);
            let edits = windows_habits(&l);
            if edits.is_empty() {
                Cow::Borrowed(cmd)
            } else {
                Cow::Owned(edited(&l.text, edits))
            }
        }
    }
}

/// Where output is sent to `nul` or `$null`, in the words of the shell. (To
/// Bash `nul` is a file, one that Windows can hardly delete again.)
fn to_nothing(l: &Lexed, name: &str) -> Vec<(Range<usize>, String)> {
    static NOTHING: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)>[ \t]*(nul|\$null)(?:[\s|&;)}]|$)"));
    let plain: String = l.code(false).iter().collect();
    let groups = NOTHING.captures_iter(&plain).filter_map(|c| c.get(1)).filter(|g| g.as_str() != name);
    groups.map(|g| (plain[..g.start()].chars().count(), g.as_str().chars().count())).map(|(from, n)| (from..from + n, name.to_string())).collect()
}

/// What people used to Windows write and Bash would misread: `C:\a\b`,
/// `cd /d`, `> nul`, `2>$null`, `.venv\Scripts\activate`, `| find "x"`, the
/// words of `xcopy`, and `$_` in a script for PowerShell.
fn windows_habits(l: &Lexed) -> Vec<(Range<usize>, String)> {
    let mut out: Vec<(Range<usize>, String)> = l.folders.iter().map(|f| (f.clone(), l.slice(f).replace('\\', "/"))).collect();
    let nested = l.code(false);
    out.extend(to_nothing(l, "/dev/null"));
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
        if let Some((_, own)) = RENAMED.iter().find(|(w, _)| *w == name && head.len() == w.len()) {
            out.push((head.clone(), own.to_string()));
        } else if name == "type" && p.words[1..].iter().any(|w| names_file(&l.slice(w))) {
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
    out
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
    let Some(wanted) = args.iter().find(|a| find_switch(a).is_none()) else { return false };
    let quoted = wanted.starts_with(HIDDEN);
    !args.iter().any(|a| a.starts_with(['-', '!', '\\'])) && (p.piped || quoted && args.iter().any(|a| find_switch(a).is_some()))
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
        let l = Lexed::new(rest);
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
    let l = Lexed::new(command);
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

/// Windows PowerShell 5.1 wraps what a program writes to stderr in error
/// records under `2>&1`. PUNI reads both anyway, so a merge at the end of a
/// statement goes, unless its output is kept (`$x = …`, `( … )`).
fn without_merge(cmd: &str) -> Cow<'_, str> {
    const MERGE: [char; 4] = ['2', '>', '&', '1'];
    let l = Lexed::new(cmd);
    if !cmd.contains("2>&1") || !l.whole {
        return Cow::Borrowed(cmd);
    }
    let code = l.code(true);
    let mut edits = Vec::new();
    let (mut depth, mut from) = (0i32, 0);
    for i in 0..code.len() {
        match code[i] {
            '(' | '{' => depth += 1,
            ')' | '}' => depth -= 1,
            ';' | '\n' => from = i + 1,
            '2' if depth == 0 && code[i..].starts_with(&MERGE) => {
                let after = code[i + 4..].iter().position(|c| !matches!(c, ' ' | '\t' | '\r')).map(|n| i + 4 + n);
                let ends = after.is_none_or(|a| matches!(code[a], ';' | '\n') || matches!(code[a], '&' | '|') && code.get(a + 1) == Some(&code[a]));
                if ends && code[from..i].iter().find(|c| !c.is_whitespace()) != Some(&'$') {
                    edits.push((i..i + 4, String::new()));
                }
            }
            _ => {}
        }
    }
    Cow::Owned(edited(&l.text, edits))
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
        Some(body) => format!("function __ok($q){{if($null -ne $global:LASTEXITCODE){{$global:LASTEXITCODE -eq 0}}else{{$q}}}}\n{body}"),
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
                let run = format!("$global:LASTEXITCODE=$null; {}; $__t=__ok $?", text.trim());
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
    let from = if dialect == Dialect::Posix { behind_background(&Lexed::new(&text).code(true).iter().collect::<String>()) } else { None };
    let tail = from.map(|n| Lexed::new(&text).code(true).iter().collect::<String>()[..n].chars().count()).map(|n| text.chars().skip(n).collect::<String>()).filter(|t| !t.trim().is_empty());
    command_risk::runs(tail.as_deref().unwrap_or(&text), dialect, None).iter().any(|r| {
        let words: Vec<String> = std::iter::once(&r.head).chain(&r.args).map(|w| w.text.to_lowercase()).collect();
        stays_up(&words)
    })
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

/// What servers print once they can be used.
pub fn says_ready(output: &str) -> bool {
    let l = output.to_lowercase();
    ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:", "listening on", "listening at", "server running", "ready in", "serving http on", "running on http", "started server", "compiled successfully", "watching for file changes", "application startup complete", "ready on"].iter().any(|m| l.contains(m))
}

/// Exit codes that are an answer, not a failure. `output`: what the command
/// printed.
pub fn exit_meaning(cmd: &str, code: i32, dialect: Dialect, output: &str) -> Option<String> {
    // Programs that pass on what they are given: behind them the one before
    // decides (`rg … | select -First 5`).
    const FILTERS: &[&str] = &["head", "tail", "wc", "sort", "uniq", "cut", "tr", "less", "more", "cat", "tee", "nl", "column", "select-object", "sort-object", "measure-object", "out-string", "out-host", "tee-object", "select", "measure"];
    // PowerShell could not read the command: nothing has run.
    if dialect == Dialect::PowerShell && output.contains("ParserError") {
        return None;
    }
    let segs: Vec<_> = command_risk::segments(cmd, dialect).0.into_iter().filter(|s| !s.inner).collect();
    let words = |s: &command_risk::Segment| s.words.iter().map(|w| w.text.clone()).collect::<Vec<String>>();
    let name = |s: &command_risk::Segment| s.words.first().map(|w| program(&w.text)).unwrap_or_default();
    let mut n = segs.len().checked_sub(1)?;
    // `grep -q x a && echo yes` ends with grep's answer.
    while n > 0 && (dialect != Dialect::Posix && segs[n].piped && FILTERS.contains(&name(&segs[n]).as_str()) || segs[n].chained && matches!(name(&segs[n]).as_str(), "echo" | "printf" | "write-output" | "write-host")) {
        n -= 1;
    }
    let said = answer(&segs[n], code, dialect, output);
    if dialect != Dialect::Posix || !segs[n].piped {
        return said.map(str::to_string);
    }
    // In Bash the code is that of the last one, or of a real program in front
    // of it that failed (`shell_pipes`).
    let first = (0..n).rev().find(|i| !segs[*i].piped).unwrap_or(0);
    let real = segs[first..n].iter().find(|s| !super::shell_pipes::only_looks(&words(s)));
    match (real, said) {
        (None, said) => said.map(str::to_string),
        (Some(r), None) if FILTERS.contains(&name(&segs[n]).as_str()) => answer(r, code, dialect, output).map(str::to_string),
        // Where something was printed, `grep` has found it.
        (Some(r), Some(said)) if output.trim().is_empty() => Some(format!("{said}, unless {} itself ended with that code", name(r))),
        _ => None,
    }
}

/// What an exit code of one command says, when it is no failure.
fn answer(seg: &command_risk::Segment, code: i32, dialect: Dialect, output: &str) -> Option<&'static str> {
    let head = seg.words.first().map(|w| program(&w.text)).unwrap_or_default();
    let second = seg.words.get(1).map(|w| w.text.to_lowercase()).unwrap_or_default();
    match (head.as_str(), code) {
        ("findstr", 1) if output.contains("FINDSTR: ") => None,
        ("findstr", 1) if seg.words.iter().skip(1).any(|w| !w.text.is_ascii()) => Some("findstr finds no letters with accents, so this says nothing about the files: use grep"),
        ("grep" | "rg" | "egrep" | "fgrep" | "findstr" | "select-string" | "ag" | "ack", 1) => Some("exit code 1 here means: nothing matched"),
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
        assert_eq!(pick_from("Get-Item /c/Users/PC, '/d/ab c/x'", None, &all()).unwrap().command, "Get-Item C:/Users/PC, 'D:/ab c/x'");
        assert_eq!(run("copy a b >nul 2>$null; 'x > nul '"), "copy a b >$null 2>$null; 'x > nul '");
        assert_eq!(as_run("rd /s/q x; irm https://a.b/c/Users", Dialect::PowerShell), "rd /s/q x; irm https://a.b/c/Users");
    }

    #[test]
    fn words_behind_a_command_inside_a_word_are_its_neighbours() {
        let said = |c: &str| {
            let code = Lexed::new(c).code(false);
            let of = |p: &Part| p.words.iter().map(|w| Lexed::new(c).slice(w)).collect::<Vec<_>>().join("|");
            parts(&code).iter().map(|p| format!("{}{}{}", if p.piped { "|" } else { "" }, if p.inner { "^" } else { "" }, of(p))).collect::<Vec<_>>()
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
        for c in ["$o = npm test 2>&1; $o", "a 2>&1 | select -First 3", "$x = & {\n npm t 2>&1\n}", "(a 2>&1)", "echo 'a 2>&1'"] {
            assert_eq!(t(c), c);
        }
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
    }

    #[test]
    fn servers_and_exit_codes() {
        for c in ["npm run dev", "npx vite --port 3000", "python -m http.server 8000", "uvicorn app:app --reload", "docker compose up", "cargo watch -x test", "npx tsc --watch", "Get-Content a.log -Wait", "npx vite", "npx tsc -w", "tail -f x.log", "npm start", "yarn dev", "pnpm --filter web dev", "cd web && npm run start:dev", "uv run uvicorn app:app", "python manage.py runserver", "flask --app x run", "php -S localhost:1", "cross-env A=1 vite", "npm run test:watch", "powershell -Command \"npm run dev\"",
            "sleep 1 & npm run dev"] {
            assert!(is_server(c), "{c}");
        }
        for c in ["npm run build", "npx vite build", "docker compose up -d", "cargo test", "npm test", "python app.py", "npx vitest run", "npm install vite", "pip install uvicorn fastapi", "npm test -w packages/api", "grep -rn -w foo .", "Start-Process setup.exe -Wait", "npm i mongodb", "cat vite.config.ts",
            "npm run build:dev", "git commit -m 'npm run dev'", "npm run dev & sleep 3; curl localhost:3000", "npx storybook build", "python -m pytest", "tail -20 a.log", "docker-compose down", "npx jest --watch=false"] {
            assert!(!is_server(c), "{c}");
        }
        assert!(says_ready("  ➜  Local:   http://localhost:5173/"));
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
}
