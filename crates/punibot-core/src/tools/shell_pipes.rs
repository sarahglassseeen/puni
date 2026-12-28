//! Exit codes behind pipes. `cargo test | tail -5` ends with the code of
//! `tail`: failed tests would read as passed ones, and what stands behind `&&`
//! would run. `set -o pipefail` cures that, but it also takes `grep x big |
//! head -3` for a failure (`grep` is cut off with 141, or found nothing) and
//! then skips what Bash would run.
//!
//! So every pipeline is looked at by itself. When the commands in front of its
//! last one only look (`grep`, `ls`, `git log`), it stays as Bash has it. When
//! a real program is among them, its code is read behind the pipeline:
//! `{ cargo test | tail -5; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }`.

use std::borrow::Cow;
use std::ops::Range;

use super::shell_pick::{edited, is_assignment, program, Lexed, HIDDEN};

/// `__pipe` ends with the first code that is none of success. That may be 141
/// (120 from Python): tests that `head` cut off have not passed. `__asks` is for
/// a question (`if … | head -1`), where being cut off is no failure.
const CODES: &str = "__pipe(){ local c; for c; do [ $c = 0 ] || return $c; done; }; __asks(){ local c; for c; do case $c in 0|120|141) ;; *) return $c;; esac; done; }";

/// A script for Bash whose exit code, and every `&&` in it, sees the failures
/// of real programs in front of a pipe; and what has to be said before it.
pub fn keep_codes(cmd: &str) -> (&'static str, Cow<'_, str>) {
    if !cmd.contains('|') {
        return ("", Cow::Borrowed(cmd));
    }
    let l = Lexed::new(cmd);
    let code = l.code(false);
    // What cannot be read, reads the codes itself or shows every step gets
    // Bash's own switch.
    let plain: String = code.iter().collect();
    let found = if l.whole && !cmd.contains("PIPESTATUS") && !traces(&plain) { pipelines(&code) } else { None };
    let Some(mut found) = found else { return ("set -o pipefail", Cow::Borrowed(cmd)) };
    // (Behind a here-document without a proper end all is its text.)
    found.retain(|p| p.to <= l.sure);
    if found.is_empty() {
        return ("", Cow::Borrowed(cmd));
    }
    let mut edits = Vec::new();
    for p in found {
        // (curl says 23 when the program behind it stops reading.)
        let codes: String = p.counts.iter().map(|(n, curl)| if *curl { format!(" ${{PIPESTATUS[{n}]/#23/0}}") } else { format!(" ${{PIPESTATUS[{n}]}}") }).collect();
        edits.push((p.from..p.from, "{ ".to_string()));
        edits.push((p.to..p.to, format!("; {}{codes}; }}", if p.asks { "__asks" } else { "__pipe" })));
    }
    (CODES, Cow::Owned(edited(&l.text, edits)))
}

/// Whether what `cmd` says by its code is lost in front of a pipe, which ends as
/// Bash ends it there: `grep -q x a | cat`, `diff a b | head`. (Of `git status`
/// or `ls` it is enough to know that it has run.)
pub fn loses_its_answer(cmd: &str) -> bool {
    const SHOWS: &[&str] = &["git", "gh", "ls", "dir", "tree", "tree.com", "cat", "docker", "podman", "kubectl", "npm", "pnpm", "yarn"];
    let l = Lexed::new(cmd);
    let code = l.code(false);
    let mut r = Reader { code: &code, at: 0, found: Vec::new(), depth: 0, ticks: false, asks: false };
    let shows = SHOWS.contains(&program(&r.word()).as_str());
    r.command().is_some_and(|c| !c.real) && !shows
}

/// `set -x`: every command is printed, ours would be, too.
fn traces(plain: &str) -> bool {
    plain.split(['\n', ';', '&', '|']).any(|s| {
        let mut words = s.split_whitespace();
        words.next() == Some("set") && words.any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains('x') || w == "xtrace")
    })
}

/// A pipeline with a real program in front of its last command.
#[derive(Debug, PartialEq)]
struct Pipe {
    from: usize,
    to: usize,
    /// The commands whose codes count (which of them is curl): the real ones
    /// and the last.
    counts: Vec<(usize, bool)>,
    /// Its code decides which way the script goes: `if`, `!`, `||`.
    asks: bool,
}

/// One command of a pipeline.
struct Command {
    real: bool,
    curl: bool,
    /// Its code is an answer: `grep -q`.
    answers: bool,
    /// Where its last word ends.
    end: usize,
}

/// The pipelines of blanked command text whose codes have to be kept; `None`
/// when it is not understood.
fn pipelines(code: &[char]) -> Option<Vec<Pipe>> {
    let mut r = Reader { code, at: 0, found: Vec::new(), depth: 0, ticks: false, asks: false };
    r.list(None, &[])?;
    Some(r.found)
}

/// Reads command text the way Bash does, as far as pipelines need it.
struct Reader<'a> {
    code: &'a [char],
    at: usize,
    found: Vec<Pipe>,
    /// Commands around the one that is read.
    depth: u32,
    /// Between backquotes.
    ticks: bool,
    /// Between `if` and `then`, `while` and `do`.
    asks: bool,
}

impl Reader<'_> {
    fn peek(&self, n: usize) -> Option<char> {
        self.code.get(self.at + n).copied()
    }

    fn blanks(&mut self) {
        while self.peek(0).is_some_and(|c| c.is_whitespace() && c != '\n') {
            self.at += 1;
        }
    }

    fn space(&mut self) {
        while self.peek(0).is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    /// The word that begins here, up to anything special.
    fn word(&self) -> String {
        self.code[self.at.min(self.code.len())..].iter().take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`')).collect()
    }

    fn skip(&mut self, word: &str) {
        self.at += word.chars().count();
    }

    /// Commands up to `close` or one of the words `until`: whether a real
    /// program is among them, and the word.
    fn list(&mut self, close: Option<char>, until: &[&'static str]) -> Option<(bool, &'static str)> {
        let mut real = false;
        let end = loop {
            while let Some(c) = self.peek(0).filter(|c| c.is_whitespace() || *c == ';') {
                if c == ';' && until.contains(&";;") && matches!(self.peek(1), Some(';' | '&')) {
                    self.at += 2 + usize::from(self.peek(2) == Some('&'));
                    return Some((real, ";;"));
                }
                self.at += 1;
            }
            let Some(c) = self.peek(0) else {
                if close.is_some() || !until.is_empty() {
                    return None;
                }
                break "";
            };
            if Some(c) == close {
                self.at += 1;
                break "";
            }
            let word = self.word();
            if let Some(u) = until.iter().find(|u| **u == word) {
                self.skip(u);
                break u;
            }
            real |= self.pipeline()?;
            self.blanks();
            match (self.peek(0), self.peek(1)) {
                (Some('&'), Some('&')) | (Some('|'), Some('|')) => self.at += 2,
                (Some('&'), _) => self.at += 1,
                (None | Some(';' | '\n'), _) => {}
                (c, _) if c == close => {}
                _ => return None,
            }
        };
        Some((real, end))
    }

    /// The commands whose answer an `if` or a loop waits for.
    fn condition(&mut self, until: &'static str) -> Option<bool> {
        let before = std::mem::replace(&mut self.asks, true);
        let read = self.list(None, &[until]);
        self.asks = before;
        Some(read?.0)
    }

    fn pipeline(&mut self) -> Option<bool> {
        let mut asks = self.asks;
        // `!` and `time` stand in front of the whole pipeline.
        loop {
            match self.word().as_str() {
                "!" => {
                    self.skip("!");
                    asks = true;
                }
                "time" => {
                    self.skip("time");
                    self.blanks();
                    if self.word() == "-p" {
                        self.skip("-p");
                    }
                }
                _ => break,
            }
            self.blanks();
        }
        let from = self.at;
        let mut all: Vec<Command> = Vec::new();
        loop {
            all.push(self.command()?);
            self.blanks();
            if self.peek(0) != Some('|') || self.peek(1) == Some('|') {
                break;
            }
            // `a |& b`, and the next line behind a `|`.
            self.at += 1 + usize::from(self.peek(1) == Some('&'));
            self.space();
        }
        let last = all.len() - 1;
        // Nobody waits for `a | b &`, and `$!` has to stay what it is.
        let away = self.peek(0) == Some('&') && self.peek(1) != Some('&');
        // (A `|` here is `||`.) `if x | grep -q y` asks only what grep says.
        asks |= self.peek(0) == Some('|');
        if !away && !(asks && all[last].answers) && all[..last].iter().any(|c| c.real) {
            let counts = all.iter().enumerate().filter(|(i, c)| c.real || *i == last).map(|(i, c)| (i, c.curl)).collect();
            self.found.push(Pipe { from, to: all[last].end, counts, asks });
        }
        Some(all.iter().any(|c| c.real))
    }

    fn command(&mut self) -> Option<Command> {
        // Thousands of them inside each other would use up the stack.
        self.depth += 1;
        let read = if self.depth > 60 { None } else { self.a_command() };
        self.depth -= 1;
        read
    }

    fn a_command(&mut self) -> Option<Command> {
        let word = self.word();
        let real = match word.as_str() {
            // (word() stops at a parenthesis.)
            "" if self.peek(0) == Some('(') && self.peek(1) == Some('(') => {
                self.parentheses()?;
                false
            }
            "" if self.peek(0) == Some('(') => {
                self.at += 1;
                self.list(Some(')'), &[])?.0
            }
            "{" => {
                self.skip("{");
                self.list(None, &["}"])?.0
            }
            "if" => {
                self.skip("if");
                let mut real = false;
                loop {
                    real |= self.condition("then")?;
                    let (r, word) = self.list(None, &["elif", "else", "fi"])?;
                    real |= r;
                    if word == "else" {
                        real |= self.list(None, &["fi"])?.0;
                    }
                    if word != "elif" {
                        break real;
                    }
                }
            }
            "while" | "until" => {
                self.skip(&word);
                self.condition("do")? | self.list(None, &["done"])?.0
            }
            "for" | "select" => {
                self.skip(&word);
                self.values()?;
                self.list(None, &["done"])?.0
            }
            "case" => {
                self.skip("case");
                self.branches()?
            }
            "[[" => {
                while !self.code[self.at..].starts_with(&[']', ']']) {
                    self.at += 1;
                    self.peek(0)?;
                }
                self.at += 2;
                false
            }
            "function" => {
                self.skip("function");
                self.blanks();
                self.skip(&self.word());
                self.blanks();
                if self.peek(0) == Some('(') {
                    self.parentheses()?;
                }
                self.space();
                self.command()?;
                false
            }
            "then" | "do" | "done" | "fi" | "esac" | "elif" | "else" | "}" | "coproc" => return None,
            _ => return self.simple(),
        };
        // `done < a > b`, `} 2>&1`
        let end = self.at;
        let behind = self.words()?;
        Some(Command { real, curl: false, answers: false, end: behind.1.max(end) })
    }

    /// `f in *.txt; do`, `((i = 0; i < 3; i++)); do`
    fn values(&mut self) -> Option<()> {
        loop {
            while self.peek(0).is_some_and(|c| c.is_whitespace() || c == ';') {
                self.at += 1;
            }
            if self.word() == "do" {
                self.skip("do");
                return Some(());
            }
            if self.peek(0)? == '(' {
                self.parentheses()?;
            } else {
                let from = self.at;
                self.one(false)?;
                if self.at == from {
                    return None;
                }
            }
        }
    }

    /// `"$x" in a|b) …;; *) …;; esac`
    fn branches(&mut self) -> Option<bool> {
        loop {
            self.space();
            if self.word() == "in" {
                self.skip("in");
                break;
            }
            let from = self.at;
            self.one(false)?;
            if self.at == from {
                return None;
            }
        }
        let mut real = false;
        loop {
            self.space();
            if self.word() == "esac" {
                self.skip("esac");
                return Some(real);
            }
            self.at += usize::from(self.peek(0) == Some('('));
            let mut depth = 0;
            loop {
                match self.peek(0)? {
                    '(' => depth += 1,
                    ')' if depth == 0 => break,
                    ')' => depth -= 1,
                    _ => {}
                }
                self.at += 1;
            }
            self.at += 1;
            let (r, word) = self.list(None, &[";;", "esac"])?;
            real |= r;
            if word == "esac" {
                return Some(real);
            }
        }
    }

    /// Goes behind the parenthesis that closes the one here.
    fn parentheses(&mut self) -> Option<()> {
        self.closed('(', ')')
    }

    /// Goes behind the `end` of the next `begin`.
    fn closed(&mut self, begin: char, end: char) -> Option<()> {
        let mut depth = 0;
        loop {
            let c = self.peek(0)?;
            self.at += 1;
            depth += i32::from(c == begin) - i32::from(c == end);
            if depth == 0 && c == end {
                return Some(());
            }
        }
    }

    /// Reads one word with what runs inside it. `first`: `name()` may begin a
    /// function here; `true` when it did.
    fn one(&mut self, first: bool) -> Option<bool> {
        let from = self.at;
        while let Some(c) = self.peek(0) {
            let before = if self.at > from { Some(self.code[self.at - 1]) } else { None };
            match c {
                c if c.is_whitespace() => break,
                ';' | ')' => break,
                '`' if self.ticks => break,
                '`' => {
                    self.at += 1;
                    self.ticks = true;
                    self.list(Some('`'), &[])?;
                    self.ticks = false;
                }
                '$' if self.peek(1) == Some('{') => self.closed('{', '}')?,
                // `>|`, `2>&1`, `&>`
                '|' if before == Some('>') => self.at += 1,
                '&' if matches!(before, Some('>' | '<')) || self.peek(1) == Some('>') => self.at += 1,
                '|' | '&' => break,
                '(' => match before {
                    Some('$' | HIDDEN) if self.peek(1) == Some('(') => self.parentheses()?,
                    // Between backquotes a quote of its own may hide the end.
                    Some('$' | HIDDEN | '<' | '>' | '=') => {
                        let ticks = std::mem::take(&mut self.ticks);
                        self.at += 1;
                        self.list(Some(')'), &[])?;
                        self.ticks = ticks;
                    }
                    // A wildcard: `!(a|b)`
                    Some('?' | '*' | '+' | '@' | '!') => self.parentheses()?,
                    Some(_) if first => {
                        self.at += 1;
                        self.blanks();
                        if self.peek(0) != Some(')') {
                            return None;
                        }
                        self.at += 1;
                        self.space();
                        self.command()?;
                        return Some(true);
                    }
                    _ => return None,
                },
                _ => self.at += 1,
            }
        }
        Some(false)
    }

    /// The words up to the end of a command, and where the last one ends.
    fn words(&mut self) -> Option<(Vec<Range<usize>>, usize)> {
        let mut out: Vec<Range<usize>> = Vec::new();
        loop {
            self.blanks();
            let from = self.at;
            if self.one(out.is_empty())? {
                return Some((Vec::new(), self.at));
            }
            if self.at == from {
                let end = out.last().map_or(0, |w| w.end);
                return Some((out, end));
            }
            out.push(from..self.at);
        }
    }

    fn simple(&mut self) -> Option<Command> {
        let (words, end) = self.words()?;
        let words: Vec<String> = words.into_iter().map(|w| self.code[w].iter().collect()).collect();
        // (No words: a function was made.)
        if words.is_empty() {
            return (end > 0).then_some(Command { real: false, curl: false, answers: false, end });
        }
        let name = own_words(&words).first().map(|w| program(w)).unwrap_or_default();
        let answers = matches!(name.as_str(), "grep" | "egrep" | "fgrep" | "rg" | "findstr" | "diff" | "cmp" | "jq" | "test" | "[");
        Some(Command { real: !only_looks(&words), curl: name == "curl", answers, end })
    }
}

// --------------------------------------------------------- what only looks

/// The words of a command without redirections, `NAME=value` and programs that
/// only start another one (`env`, `timeout 5`, `xargs -n1`).
fn own_words(words: &[String]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut target = false;
    for w in words {
        // `> file`, `2>&1`, `< in`
        let bare = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if std::mem::take(&mut target) {
            continue;
        }
        if bare.starts_with(['<', '>']) && !bare.starts_with("<(") && !bare.starts_with(">(") {
            target = bare.trim_start_matches(['<', '>', '|', '-']).is_empty();
            continue;
        }
        out.push(w);
    }
    loop {
        let skip = out.iter().take_while(|w| is_assignment(w)).count();
        out.drain(..skip);
        let starts = out.first().map(|w| program(w)).is_some_and(|n| matches!(n.as_str(), "env" | "command" | "builtin" | "exec" | "nohup" | "nice" | "sudo" | "winpty" | "stdbuf" | "timeout" | "xargs"));
        if !starts || out.len() < 2 {
            return out;
        }
        let number = |w: &str| w.starts_with(|c: char| c.is_ascii_digit());
        let options = out[1..].iter().take_while(|w| w.starts_with('-') || number(w) || is_assignment(w) || **w == "{}").count();
        if options + 1 >= out.len() {
            return out;
        }
        out.drain(..=options);
    }
}

/// Programs that print what they find: with a code other than 0 they say
/// "nothing there", not "it went wrong".
const LOOKS: &[&str] = &[
    "grep", "egrep", "fgrep", "zgrep", "rg", "ag", "ack", "ls", "dir", "tree", "tree.com", "cat", "zcat", "tac", "bat", "head", "tail", "less", "more", "more.com", "sed", "awk", "gawk", "uniq", "wc", "cut", "tr", "nl", "rev", "fold", "expand", "column", "paste", "join", "comm",
    "diff", "cmp", "echo", "printf", "yes", "seq", "shuf", "date", "cal", "pwd", "cd", "pushd", "popd", "stat", "file", "du", "df", "basename", "dirname", "realpath", "readlink", "cygpath", "which", "type", "whereis", "hash", "env", "printenv", "set", "export", "declare", "local", "alias", "id", "whoami",
    "hostname", "uname", "uptime", "ps", "top", "tasklist", "netstat", "ss", "lsof", "ipconfig", "ifconfig", "systeminfo", "driverquery", "wmic", "where", "findstr", "jq", "yq", "xxd", "od", "hexdump", "strings", "base64", "tee", "true", ":", "test",
    "[", "read", "history", "man", "tput", "sleep", "xargs", "exiftool", "ffprobe", "pdftotext", "bzcat", "xzcat", "zipinfo", "iconv", "fmt", "nm", "objdump", "readelf", "ldd",
];

/// Whether a command only shows something. What it cannot tell is taken for a
/// real program.
pub fn only_looks(words: &[String]) -> bool {
    let words = own_words(words);
    let Some(head) = words.first() else { return true };
    let name = program(head);
    let args = &words[1..];
    let has = |list: &[&str]| args.iter().any(|a| list.contains(a));
    // (`pytest -v` runs the tests: it asks for no version.)
    if LOOKS.contains(&name.as_str()) || has(&["--help"]) || !args.is_empty() && args.iter().all(|a| matches!(*a, "--version" | "-h" | "help" | "version")) {
        return true;
    }
    // The first words that are no options, nor the values of these.
    let plain = |valued: &[&str]| -> Vec<&str> { args.iter().enumerate().filter(|(i, a)| !a.starts_with('-') && (*i == 0 || !valued.contains(&args[i - 1]))).map(|(_, a)| *a).collect() };
    match name.as_str() {
        "git" => {
            let plain = plain(&["-C", "-c", "--git-dir", "--work-tree", "--namespace"]);
            let Some((sub, rest)) = plain.split_first() else { return true };
            match *sub {
                "log" | "show" | "status" | "blame" | "grep" | "ls-files" | "ls-tree" | "describe" | "rev-parse" | "rev-list" | "reflog" | "shortlog" | "cat-file" | "for-each-ref" | "show-ref" | "show-branch" | "name-rev" | "merge-base" | "whatchanged" | "count-objects" | "version" | "help" => true,
                // As a check: `git diff --check`.
                "diff" => !has(&["--check", "--exit-code", "--quiet"]),
                "branch" | "tag" => !has(&["-d", "-D", "-m", "-M", "-c", "-C", "-f", "--delete", "--move", "--copy", "--force", "-u", "--unset-upstream"]) && (rest.is_empty() || has(&["-l", "--list", "--contains", "--merged", "--no-merged", "--points-at"])),
                "remote" => matches!(rest.first(), None | Some(&("show" | "get-url"))),
                "stash" => matches!(rest.first(), Some(&("list" | "show"))),
                "worktree" => rest.first() == Some(&"list"),
                "config" => has(&["-l", "--list", "--get", "--get-all", "--get-regexp", "--show-origin"]) || matches!(rest.first(), Some(&("get" | "list"))),
                _ => false,
            }
        }
        "gh" => {
            let plain = plain(&["-R", "--repo"]);
            !has(&["--exit-status"]) && (plain.first() == Some(&"search") || matches!(plain.get(1), Some(&("list" | "view" | "status" | "diff"))))
        }
        // `find . -name '*.py' -exec python -m py_compile {} +` ends with 1, too.
        "find" | "fd" => args.iter().position(|a| matches!(*a, "-exec" | "-execdir" | "-ok" | "-okdir" | "-x" | "-X" | "--exec" | "--exec-batch")).is_none_or(|i| only_looks(&args[i + 1..].iter().map(|a| a.to_string()).collect::<Vec<_>>())),
        // As checks: `sha256sum -c SUMS`, `sort -c a.txt`.
        "sort" | "md5sum" | "sha1sum" | "sha224sum" | "sha256sum" | "sha384sum" | "sha512sum" | "b2sum" | "cksum" => !args.iter().any(|a| a.starts_with("--check") || a.starts_with('-') && !a.starts_with("--") && a.contains(['c', 'C'])),
        "docker" | "podman" => matches!(plain(&["-c", "--context", "-H", "--host"]).first(), Some(&("ps" | "images" | "logs" | "inspect" | "version" | "info" | "stats" | "top" | "history"))),
        "kubectl" => matches!(plain(&["-n", "--namespace", "--context", "--kubeconfig"]).first(), Some(&("get" | "describe" | "logs" | "top" | "explain" | "version" | "api-resources"))),
        "npm" | "pnpm" | "yarn" => matches!(plain(&["--prefix", "-C", "--dir"]).first(), Some(&("ls" | "list" | "ll" | "view" | "info" | "outdated" | "why" | "root" | "bin" | "search"))),
        "pip" | "pip3" => matches!(plain(&[]).first(), Some(&("list" | "show" | "freeze" | "index"))),
        "cargo" => has(&["--list"]) || matches!(plain(&[]).first(), Some(&("tree" | "metadata" | "search"))),
        "go" => matches!(plain(&[]).first(), Some(&("list" | "env" | "doc"))),
        "adb" => matches!(plain(&["-s", "-H", "-P", "-t"]).first(), Some(&("devices" | "logcat" | "version"))),
        // `tar tzf a.tgz`, `unzip -l a.zip`, `perl -ne '…'` without `-i`
        "tar" => has(&["--list"]) || args.first().map(|a| a.trim_start_matches('-')).is_some_and(|a| a.contains('t') && a.chars().all(|c| "tvfzjJap".contains(c))),
        "unzip" => has(&["-l", "-v", "-Z", "-Z1", "-p"]),
        "perl" => args.first().and_then(|a| a.strip_prefix('-')).is_some_and(|a| a.ends_with('e') && a.contains(['n', 'p']) && a.chars().all(|c| "nplae0".contains(c))),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(cmd: &str) -> String {
        let (before, script) = keep_codes(cmd);
        assert_eq!(before, if script == cmd { "" } else { CODES }, "{cmd}");
        script.into_owned()
    }

    #[test]
    fn a_pipeline_that_only_looks_stays_as_it_is() {
        for c in [
            "grep -rn needle big | head -3 && echo NEXT", "git log --oneline | head -3 && echo next", "if grep -rn needle big | head -1; then echo found; else echo no; fi", "ls | wc -l", "cat a | sort -u | uniq -c && echo x", "git -C web --no-pager diff --stat | tail -1", "find . -name '*.rs' | xargs wc -l | tail -1",
            "git branch -a | cat", "(cd src && ls) | head -2", "for f in *.txt; do echo $f; done | sort -r", "cat a | python x.py", "ls | xargs rm", "npm --version | head -1", "gh pr create --help | head -20", "docker logs web 2>&1 | grep -i error | head", "tasklist | grep node | head -1", "curl -s x > a; cat a | head",
            "cat a |& tee b | head", "FOO=1 env | sort | head", "echo 'npm test | tail'; [[ $a == b ]] || ls", "echo $((1 | 2)) | cat", "echo ${x%|*} ${y:-a;b} | cat", "x=$(git tag | tail -1)", "diff a b | head", "! ls | grep x", "npm run dev | tee log &", "if npm test | grep -q ok; then echo yes; fi", "until node a.js | grep -q up; do sleep 1; done",
        ] {
            assert_eq!(kept(c), c);
        }
    }

    #[test]
    fn behind_a_real_program_the_code_is_read() {
        for (c, want) in [
            ("npm test 2>&1 | tail -3 && git commit -m x", "{ npm test 2>&1 | tail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } && git commit -m x"),
            ("cd web && cat a | node x.js | tee log | tail -5", "cd web && { cat a | node x.js | tee log | tail -5; __pipe ${PIPESTATUS[1]} ${PIPESTATUS[3]}; }"),
            ("grep x big | head -3 && cargo test | tail -3", "grep x big | head -3 && { cargo test | tail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }"),
            ("if npm test | tail -3; then npm t | tail -1; fi", "if { npm test | tail -3; __asks ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }; then { npm t | tail -1; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }; fi"),
            ("! npm test | tail -3 && echo bad", "! { npm test | tail -3; __asks ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } && echo bad"),
            ("npm test | grep -q ok && git commit; npm test | grep -q ok || echo no", "{ npm test | grep -q ok; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } && git commit; npm test | grep -q ok || echo no"),
            ("time -p FOO=1 npm test | tail -3 # why", "time -p { FOO=1 npm test | tail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } # why"),
            ("out=\"$(npm test | tail -3)\"; echo \"$out\"", "out=\"$({ npm test | tail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; })\"; echo \"$out\""),
            ("(cd web && npm test) 2>&1 | tail -3", "{ (cd web && npm test) 2>&1 | tail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }"),
            ("npm test |\n  tail -3\necho x", "{ npm test |\n  tail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }\necho x"),
            ("npm test 2>&1 |\\\ntail -3\necho x", "{ npm test 2>&1 |\\\ntail -3; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }\necho x"),
            ("cat <<EOF | node - | tail -1\na | b\nEOF\nls | head", "{ cat <<EOF | node - | tail -1; __pipe ${PIPESTATUS[1]} ${PIPESTATUS[2]}; }\na | b\nEOF\nls | head"),
            ("curl -s x | head -c 9 && echo y", "{ curl -s x | head -c 9; __pipe ${PIPESTATUS[0]/#23/0} ${PIPESTATUS[1]}; } && echo y"),
            ("npm test | while read l; do echo \"$l\"; done; ls", "{ npm test | while read l; do echo \"$l\"; done; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }; ls"),
            ("case $x in a|b) npm t | tail -1;; *) ls | head;; esac", "case $x in a|b) { npm t | tail -1; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; };; *) ls | head;; esac"),
            ("f() { npm t | tail -1; }; f", "f() { { npm t | tail -1; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }; }; f"),
            ("(echo no; exit 4) | tail -5", "{ (echo no; exit 4) | tail -5; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }"),
            ("git push 2>&1 | tail -1 || echo `node a | head -1`", "{ git push 2>&1 | tail -1; __asks ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } || echo `{ node a | head -1; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }`"),
            ("git diff --check | cat && git commit", "{ git diff --check | cat; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } && git commit"),
            ("make >| log |& tail", "{ make >| log |& tail; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; }"),
            ("pytest -v 2>&1 | tail -20 && git commit", "{ pytest -v 2>&1 | tail -20; __pipe ${PIPESTATUS[0]} ${PIPESTATUS[1]}; } && git commit"),
        ] {
            assert_eq!(kept(c), want);
        }
    }

    #[test]
    fn what_is_not_understood_gets_the_switch() {
        let (deep, functions, names) = ("( ".repeat(50_000) + "npm t | tail", "function a\n".repeat(20_000) + "npm t | tail", "a() ".repeat(20_000) + "npm t | tail");
        for c in ["npm test | tail -3; echo ${PIPESTATUS[0]}", "set -ex; npm test | tail", "npm test | tail -3; done", "if npm test | tail; echo", "coproc a | b", "npm test | tail 'x", &deep, &functions, &names] {
            assert_eq!(keep_codes(c), ("set -o pipefail", Cow::Borrowed(c)));
        }
    }

    #[test]
    fn programs_that_only_look() {
        let looks = |c: &str| only_looks(&c.split(' ').map(str::to_string).collect::<Vec<_>>());
        for c in ["git log", "git tag -l v*", "git stash list", "env A=1 git status", "timeout 5 ls", "xargs -n 1 grep x", "xargs", "env", "> a cat b", "FOO=1", "npm ls", "cargo --version", "kubectl -n x get pods", "sudo cat a", "tar tzf a.tgz", "tar -tvf a", "unzip -l a.zip", "perl -lane x", "perl -pe s/a/b/", "sort -t, -k2 a", "sort -u", "sha256sum a", "find . -name x -exec grep -l y {} +", "find . -newer a", "gh run view 1", "node --version", "pytest -h"] {
            assert!(looks(c), "{c}");
        }
        for c in ["git push", "git tag v1", "git stash", "git branch -D x", "npm test", "xargs -0 python a.py", "make", "./a.sh", "$CMD x", "false", "exit 3", "env A=1 npm t", "npx tsc", "gh pr merge 1", "pip check", "npm audit", "docker build .", "tar xzf a.tgz", "tar -cf a.tar t", "tar -xf t.tar", "unzip a.zip", "unzip -t a.zip", "perl t.pl", "perl -i -pe x a", "pytest -v", "ctest -V", "node -v", "sort -c a", "sort --check=quiet a", "sha256sum -c SUMS", "md5sum --check a", "find . -name x -exec python -m py_compile {} +", "fd -e py -x ruff check", "gh run view 1 --exit-status", "git diff --check"] {
            assert!(!looks(c), "{c}");
        }
    }
}
