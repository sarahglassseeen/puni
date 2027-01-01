//! What a program in another language does, as far as its text shows: the
//! commands it starts and the files it writes, deletes, moves or reads.
//!
//! The text is read as names, strings and signs, never run. A command or a path
//! counts when it stands there: as a string, in a variable that was given one
//! (`P = 'KeToan/so.csv'`), put together from such (`os.path.join(D, 'a.csv')`,
//! `Path('data') / name`, `f'KeToan/{name}.csv'`), or as what a loop goes
//! through (`for p in glob.glob('KeToan/*.csv')`). What only shows at run time
//! says nothing here.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::coding::command_files::{file, Effect, Role, UNKNOWN};
use crate::coding::command_risk::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lang {
    Python,
    /// JavaScript and TypeScript.
    Js,
    Ruby,
    Perl,
    Php,
    /// Go, Lua and others that look like them.
    Other,
}

impl Lang {
    pub(super) fn of_ext(ext: &str) -> Option<Self> {
        Some(match ext {
            "py" | "pyw" => Lang::Python,
            "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "tsx" | "jsx" => Lang::Js,
            "rb" => Lang::Ruby,
            "pl" => Lang::Perl,
            "php" => Lang::Php,
            "go" | "lua" | "r" | "jl" | "groovy" | "vbs" | "wsf" | "csx" | "ex" | "exs" => Lang::Other,
            _ => return None,
        })
    }

    pub(super) fn of_program(name: &str) -> Option<Self> {
        Some(match name {
            "python" | "python3" | "py" | "pythonw" | "pypy" | "pypy3" => Lang::Python,
            "node" | "nodejs" | "deno" | "bun" | "tsx" | "ts-node" | "cscript" | "wscript" => Lang::Js,
            "ruby" => Lang::Ruby,
            "perl" => Lang::Perl,
            "php" => Lang::Php,
            "lua" | "luajit" | "rscript" | "julia" | "groovy" | "elixir" | "osascript" | "jshell" => Lang::Other,
            _ => return None,
        })
    }
}

/// A command a program starts: a line for a shell, or words that need none.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Started {
    pub text: String,
    /// The folder it is started in, when the call names one.
    pub dir: Option<String>,
    /// Its words were given one by one.
    pub words: bool,
}

/// What a program puts into a file, as far as that stands in its text.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Filled {
    /// (Of a name that only shows at run time the ending is left: `*.ts`.)
    pub path: PathBuf,
    /// All of it, when that is known.
    pub text: Option<String>,
    /// It goes behind what the file holds.
    pub adds: bool,
    /// Else the words that are taken out ("" for none) and those put in.
    pub pairs: Vec<(String, String)>,
}

/// What a program does.
#[derive(Debug, Default)]
pub(super) struct Done {
    pub starts: Vec<Started>,
    pub files: Vec<Effect>,
    pub puts: Vec<Filled>,
    /// It writes or deletes something whose path only shows at run time.
    pub unseen: bool,
}

impl Effect {
    /// What a program for the interpreter `name` does to files, as far as its
    /// text names them. `here`: where it runs.
    pub(crate) fn of_code(text: &str, name: &str, here: &Path) -> Vec<Effect> {
        Lang::of_program(name).map_or_else(Vec::new, |lang| read(text, lang, Some(here), None).files)
    }
}

/// Reads a program. `here`: where it runs. `script`: its own file.
pub(super) fn read(text: &str, lang: Lang, here: Option<&Path>, script: Option<&Path>) -> Done {
    read_with(text, lang, here, script, &[])
}

/// ... `given`: what stands behind the script's name, for `sys.argv[1]`.
pub(super) fn read_with(text: &str, lang: Lang, here: Option<&Path>, script: Option<&Path>, given: &[String]) -> Done {
    let toks = Lexer { chars: text.chars().collect(), at: 0, lang, out: Vec::new(), depth: 0 }.all();
    let mut r = Reader { toks: &toks, lang, here, vars: HashMap::new(), given: HashMap::new(), docs: Vec::new(), brought: OnceCell::new(), done: Done::default() };
    if let Some(f) = script {
        let dir = f.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
        for (n, v) in [("__file__", f.to_string_lossy().into_owned()), ("__filename", f.to_string_lossy().into_owned()), ("import.meta.url", f.to_string_lossy().into_owned()), ("__dirname", dir.clone()), ("__dir__", dir.clone()), ("import.meta.dirname", dir.clone()), ("import.meta.dir", dir.clone()), ("__DIR__", dir)] {
            r.vars.insert(n.to_string(), Val::Text(v));
        }
        let own = f.to_string_lossy().into_owned();
        for (n, front) in [("sys.argv", vec![own.clone()]), ("argv", vec![own.clone()]), ("$argv", vec![own.clone()]), ("process.argv", vec!["node".into(), own.clone()]), ("Bun.argv", vec!["bun".into(), own]), ("ARGV", Vec::new()), ("Deno.args", Vec::new())] {
            r.vars.insert(n.to_string(), Val::List(front.into_iter().chain(given.iter().cloned()).map(Val::Text).collect()));
        }
    }
    r.statements();
    r.done
}

// ------------------------------------------------------------------- words

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// `os.path.join`, `$x`; behind a bracket `.save`.
    Name(String),
    /// A string. What is filled in stands between two marks.
    Text(String),
    /// A command line: between backticks, or `$` and backticks (zx, Bun).
    Shell(String),
    Number(String),
    /// `=` only where something is assigned, `±` where it is added (`+=`); `~`
    /// for every comparison, `→` for `=>`.
    Sign(char),
    Line,
}

/// Around what is filled into a string.
const OPEN: char = '\u{1}';
const CLOSE: char = '\u{2}';
/// A part nobody knows, while the program is read: `Đang tải…` in a string has none.
/// Outside it is told as [`UNKNOWN`], see [`told`].
const HOLE: char = '\u{3}';

fn told(t: &str) -> String {
    t.replace(HOLE, &UNKNOWN.to_string())
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    lang: Lang,
    out: Vec<Tok>,
    /// Round and square brackets that are open: a line goes on in them.
    depth: usize,
}

impl Lexer {
    fn peek(&self, n: usize) -> Option<char> {
        self.chars.get(self.at + n).copied()
    }

    fn is(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(i, c)| self.peek(i) == Some(c))
    }

    fn skip_to(&mut self, end: &str) {
        while self.at < self.chars.len() && !self.is(end) {
            self.at += 1;
        }
    }

    fn all(mut self) -> Vec<Tok> {
        let hashes = matches!(self.lang, Lang::Python | Lang::Ruby | Lang::Perl | Lang::Php);
        let slashes = matches!(self.lang, Lang::Js | Lang::Php | Lang::Other);
        while let Some(c) = self.peek(0) {
            match c {
                '\n' => {
                    self.at += 1;
                    if self.depth == 0 {
                        self.out.push(Tok::Line);
                    }
                }
                '\\' if self.peek(1) == Some('\n') => self.at += 2,
                '\\' if self.is("\\\r\n") => self.at += 3,
                c if c.is_whitespace() => self.at += 1,
                '#' if hashes => self.skip_to("\n"),
                '-' if self.lang == Lang::Other && self.is("--") && self.peek(2) != Some('-') && matches!(self.out.last(), None | Some(Tok::Line)) => self.skip_to("\n"),
                '/' if slashes && self.is("//") => self.skip_to("\n"),
                '/' if slashes && self.is("/*") => {
                    self.at += 2;
                    self.skip_to("*/");
                    self.at += 2;
                }
                '/' if self.lang == Lang::Js && self.pattern_starts() => self.pattern(),
                '\'' | '"' => self.string(c, ""),
                '`' => {
                    self.at += 1;
                    let t = self.until('`', self.lang == Lang::Js);
                    let zx = matches!(self.out.last(), Some(Tok::Name(n)) if n == "$" || n.ends_with(".$"));
                    if self.lang == Lang::Js && !zx {
                        self.out.push(Tok::Text(t));
                    } else {
                        if zx {
                            self.out.pop();
                        }
                        self.out.push(Tok::Shell(t));
                    }
                }
                c if c.is_ascii_digit() => {
                    let from = self.at;
                    while self.peek(0).is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
                        self.at += 1;
                    }
                    self.out.push(Tok::Number(self.chars[from..self.at].iter().collect()));
                }
                c if c.is_alphabetic() || matches!(c, '_' | '$' | '@') => self.name(String::new()),
                // `).save(`, `]?.x`, `->x`, `::x`
                '.' | '-' | ':' | '?' if self.dot() > 0 && self.chars.get(self.at + self.dot()).is_some_and(|n| n.is_alphabetic() || matches!(n, '_' | '$')) => {
                    self.at += self.dot();
                    self.name(".".into());
                }
                _ => self.sign(c),
            }
        }
        self.out
    }

    /// The length of what joins a name to the one before it.
    fn dot(&self) -> usize {
        ["?.", "->", "::", "."].iter().find(|d| self.is(d)).map_or(0, |d| d.len())
    }

    fn name(&mut self, mut out: String) {
        loop {
            while self.peek(0).is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '@')) {
                out.extend(self.peek(0));
                self.at += 1;
            }
            let dot = self.dot();
            if dot == 0 || !self.chars.get(self.at + dot).is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '$')) {
                break;
            }
            out.push('.');
            self.at += dot;
        }
        // r'…', f"…", b'…', rb"…"
        let low = out.to_ascii_lowercase();
        if self.lang == Lang::Python && matches!(self.peek(0), Some('\'' | '"')) && low.len() <= 2 && low.chars().all(|c| "rbfu".contains(c)) {
            let q = self.peek(0).unwrap_or('"');
            return self.string(q, &low);
        }
        // %w[…], qw(…), q{…}, qx(…)
        if self.lang == Lang::Perl && matches!(out.as_str(), "qw" | "q" | "qq" | "qx") {
            if let Some(end) = self.peek(0).and_then(closing) {
                self.at += 1;
                let t = self.until(end, out != "q" && out != "qw");
                return match out.as_str() {
                    "qw" => self.list(&t),
                    "qx" => self.out.push(Tok::Shell(t)),
                    _ => self.out.push(Tok::Text(t)),
                };
            }
        }
        self.out.push(Tok::Name(out));
    }

    /// The words of `%w[a b]` as the list they are.
    fn list(&mut self, words: &str) {
        self.out.push(Tok::Sign('['));
        for w in words.split_whitespace() {
            self.out.push(Tok::Text(w.to_string()));
            self.out.push(Tok::Sign(','));
        }
        self.out.push(Tok::Sign(']'));
    }

    fn sign(&mut self, c: char) {
        const COMPARE: &[&str] = &["===", "!==", "<=>", "==", "!=", "<=", ">=", "=~", "!~", "-=", "*=", "/=", "|=", "&&=", "||=", "??=", "%=", "&=", "**", "&&", "||", "??", "++", "--"];
        if self.lang == Lang::Ruby && c == '%' && matches!(self.peek(1), Some('w' | 'x' | 'q' | 'Q' | 'W')) {
            if let Some(end) = self.peek(2).and_then(closing) {
                let kind = self.peek(1).unwrap_or('q');
                self.at += 3;
                let t = self.until(end, true);
                return match kind {
                    'w' | 'W' => self.list(&t),
                    'x' => self.out.push(Tok::Shell(t)),
                    _ => self.out.push(Tok::Text(t)),
                };
            }
        }
        if self.is("=>") {
            self.at += 2;
            return self.out.push(Tok::Sign('→'));
        }
        if self.is(":=") {
            self.at += 2;
            return self.out.push(Tok::Sign('='));
        }
        if self.is("+=") || self.is(".=") {
            self.at += 2;
            return self.out.push(Tok::Sign('±'));
        }
        if let Some(s) = COMPARE.iter().find(|s| self.is(s)) {
            self.at += s.len();
            return self.out.push(Tok::Sign('~'));
        }
        match c {
            '(' | '[' => self.depth += 1,
            ')' | ']' => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        self.at += 1;
        self.out.push(Tok::Sign(c));
    }

    /// Whether `/` begins a pattern here, no division.
    fn pattern_starts(&self) -> bool {
        match self.out.last() {
            None | Some(Tok::Line) => true,
            Some(Tok::Sign(c)) => !matches!(c, ')' | ']' | '}'),
            Some(Tok::Name(n)) => matches!(n.as_str(), "return" | "typeof" | "case" | "in" | "of"),
            _ => false,
        }
    }

    fn pattern(&mut self) {
        let (from, mut set) = (self.at, false);
        self.at += 1;
        while let Some(c) = self.peek(0) {
            match c {
                '\n' => {
                    // None after all.
                    self.at = from + 1;
                    return self.out.push(Tok::Sign('/'));
                }
                '\\' => self.at += 1,
                '[' => set = true,
                ']' => set = false,
                '/' if !set => break,
                _ => {}
            }
            self.at += 1;
        }
        self.at += 1;
        while self.peek(0).is_some_and(|c| c.is_ascii_alphabetic()) {
            self.at += 1;
        }
        self.out.push(Tok::Number(self.chars[from..self.at.min(self.chars.len())].iter().collect()));
    }

    fn string(&mut self, q: char, prefix: &str) {
        let triple = self.lang == Lang::Python && self.peek(1) == Some(q) && self.peek(2) == Some(q);
        let raw = prefix.contains('r') || q == '\'' && matches!(self.lang, Lang::Ruby | Lang::Perl | Lang::Php);
        let fills = prefix.contains('f') || q == '"' && matches!(self.lang, Lang::Ruby | Lang::Perl | Lang::Php);
        self.at += if triple { 3 } else { 1 };
        let mut t = String::new();
        while let Some(c) = self.peek(0) {
            if c == q && (!triple || self.peek(1) == Some(q) && self.peek(2) == Some(q)) {
                break;
            }
            if c == '\n' && !triple && !matches!(self.lang, Lang::Ruby | Lang::Perl | Lang::Php) {
                break;
            }
            match c {
                '\\' => self.escape(raw, &mut t),
                _ if fills && self.filling() => self.fill(&mut t),
                c => {
                    t.push(c);
                    self.at += 1;
                }
            }
        }
        self.at += if triple { 3 } else { 1 };
        self.out.push(Tok::Text(t));
    }

    fn escape(&mut self, raw: bool, t: &mut String) {
        let n = self.peek(1);
        match n {
            _ if raw => {
                t.push('\\');
                t.extend(n.filter(|n| matches!(n, '\\' | '\'')).filter(|_| self.lang == Lang::Python || n == Some('\'')));
                self.at += if matches!(n, Some('\\' | '\'')) { 2 } else { 1 };
                return;
            }
            Some('n') => t.push('\n'),
            Some('t') => t.push('\t'),
            Some('r' | '\n') => {}
            Some(c) => {
                // "C:\Users" of somebody who forgot the second one.
                if !matches!(c, '\\' | '\'' | '"' | '`' | '$' | '{' | '}' | '/' | '#' | '@') {
                    t.push('\\');
                }
                t.push(c);
            }
            None => {}
        }
        self.at += 2;
    }

    /// Whether a value is filled in here.
    fn filling(&self) -> bool {
        match self.lang {
            Lang::Python => self.peek(0) == Some('{') && self.peek(1) != Some('{'),
            Lang::Js => self.is("${"),
            Lang::Ruby => self.is("#{"),
            Lang::Perl | Lang::Php => self.peek(0) == Some('$') && self.peek(1).is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '{')) || self.is("{$"),
            Lang::Other => false,
        }
    }

    fn fill(&mut self, t: &mut String) {
        t.push(OPEN);
        if matches!(self.lang, Lang::Perl | Lang::Php) && self.peek(0) == Some('$') && self.peek(1) != Some('{') {
            t.push('$');
            self.at += 1;
            while let Some(c) = self.peek(0).filter(|c| c.is_alphanumeric() || *c == '_') {
                t.push(c);
                self.at += 1;
            }
        } else {
            if self.is("${") && self.lang != Lang::Js {
                t.push('$');
            }
            while self.peek(0).is_some_and(|c| c != '{') {
                self.at += 1;
            }
            let mut depth = 0;
            while let Some(c) = self.peek(0) {
                self.at += 1;
                depth += i32::from(c == '{') - i32::from(c == '}');
                if depth == 0 {
                    break;
                }
                if depth > 1 || c != '{' {
                    t.push(c);
                }
            }
        }
        t.push(CLOSE);
    }

    /// Up to `end`, with what is filled in.
    fn until(&mut self, end: char, fills: bool) -> String {
        let mut t = String::new();
        while let Some(c) = self.peek(0) {
            if c == end {
                break;
            }
            match c {
                '\\' => self.escape(false, &mut t),
                _ if fills && self.filling() => self.fill(&mut t),
                c => {
                    t.push(c);
                    self.at += 1;
                }
            }
        }
        self.at += 1;
        t
    }
}

fn closing(open: char) -> Option<char> {
    Some(match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        '/' | '|' | '!' => open,
        _ => return None,
    })
}

// ------------------------------------------------------------------ values

/// What a file for a moment is called here.
const PASSING: &str = "puni-passing.tmp";

#[derive(Debug, Clone, PartialEq)]
enum Val {
    /// (Of a temporary file the name is [`PASSING`].)
    /// Unknown parts are [`HOLE`].
    Text(String),
    List(Vec<Val>),
    Unknown,
}

impl Val {
    fn text(&self) -> Option<&str> {
        if let Val::Text(t) = self { Some(t) } else { None }
    }

    /// The word itself, or a mark for one nobody knows.
    fn word(&self) -> String {
        self.text().map_or_else(|| HOLE.to_string(), str::to_string)
    }

    /// The paths it stands for.
    fn paths(&self) -> Vec<String> {
        match self {
            Val::Text(t) => vec![t.clone()],
            Val::List(l) => l.iter().flat_map(Val::paths).collect(),
            Val::Unknown => Vec::new(),
        }
    }
}

/// `a` and `b` as one path.
fn join(a: &str, b: &str) -> String {
    let full = b.starts_with(['/', '\\']) || b.as_bytes().get(1) == Some(&b':');
    if a.is_empty() || full { b.to_string() } else { format!("{}/{b}", a.trim_end_matches(['/', '\\'])) }
}

fn parent(p: &str) -> String {
    let t = p.trim_end_matches(['/', '\\']);
    match t.rfind(['/', '\\']) {
        Some(i) => t[..i].to_string(),
        None if matches!(t, "." | "") => "..".into(),
        None => ".".into(),
    }
}

/// An argument: its name when it has one, its words.
type Arg<'t> = (Option<&'t str>, &'t [Tok]);

struct Reader<'t> {
    toks: &'t [Tok],
    lang: Lang,
    here: Option<&'t Path>,
    vars: HashMap<String, Val>,
    /// Where a variable gets what is in it: the words behind `s =` and `s +=`,
    /// those in `s.append(…)`.
    given: HashMap<String, Vec<Range<usize>>>,
    /// Books, documents and files that are open, by the variable they are in: `wb
    /// = excel.Workbooks.Open('gia.xlsx')`; and whether what is written goes behind
    /// what is there.
    docs: Vec<(String, String, bool)>,
    /// Filled when it is first asked for.
    brought: OnceCell<Vec<Range<usize>>>,
    done: Done,
}

const STARTERS: &[&str] = &["child_process", "childProcess", "cp", "shell", "shelljs", "sh", "util"];
const FILERS: &[&str] = &["fs", "fsp", "fse", "fs-extra", "graceful-fs", "shelljs", "shell", "Deno", "Bun", "os", "shutil", "File", "FileUtils", "IO", "Dir"];
const PYTHON_STARTERS: &[&str] = &["subprocess", "sp"];
const SHEETS: &[&str] = &["xlsx", "xlsx-js-style"];
/// Calls whose words are looked for, opened, printed or sent: what they give back
/// does not hold them.
const ONLY_ASK: &[&str] = &[
    "open", "openSync", "fopen", "read", "readlines", "readFile", "readFileSync", "readTextFile", "readTextFileSync", "file_get_contents", "Path", "exists", "existsSync", "glob", "get", "post", "put", "patch", "request", "urlopen", "fetch", "run", "check_output", "popen", "system", "exec", "execSync", "spawnSync", "getenv", "input",
    "compile", "search", "match", "matchAll", "fullmatch", "findall", "finditer", "find", "rfind", "index", "rindex", "indexOf", "lastIndexOf", "findIndex", "includes", "count", "startswith", "endswith", "startsWith", "endsWith", "split", "rsplit", "partition", "rpartition", "strip", "lstrip", "rstrip", "test", "print", "log",
];

/// Whether `name` is one of these modules: also `node:fs`, `fs/promises`.
fn is_module(name: &str, modules: &[&str]) -> bool {
    let name = name.trim_start_matches("node:").trim_end_matches("/promises");
    modules.iter().any(|m| name.eq_ignore_ascii_case(m))
}

/// The statement around an `import` or a `require` at `at`, no more than 200
/// words to either side: a bundle has no other end. `one`: only this one of
/// several between commas (`a = 1, fs = require('fs')`).
fn statement(toks: &[Tok], at: usize, one: bool) -> Range<usize> {
    let ends = |t: &Tok| matches!(t, Tok::Line | Tok::Sign(';')) || one && *t == Tok::Sign(',');
    let (mut from, mut depth) = (at, 0i32);
    while from > 0 && at - from < 200 {
        match &toks[from - 1] {
            Tok::Sign(')' | ']' | '}') => depth += 1,
            Tok::Sign('(' | '[' | '{') if depth > 0 => depth -= 1,
            Tok::Sign('{') => break,
            t if depth == 0 && ends(t) => break,
            _ => {}
        }
        from -= 1;
    }
    let (mut to, mut depth) = (at, 0i32);
    while to < toks.len() && to - at < 200 {
        match &toks[to] {
            Tok::Sign('(' | '[' | '{') => depth += 1,
            Tok::Sign(')' | ']' | '}') if depth > 0 => depth -= 1,
            Tok::Sign('}') => break,
            t if depth == 0 && ends(t) => break,
            _ => {}
        }
        to += 1;
    }
    from..to
}

/// The end of the bracket that opens at `at`.
fn close_of(toks: &[Tok], at: usize) -> usize {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(at) {
        if let Tok::Sign(c) = t {
            depth += i32::from(matches!(c, '(' | '[' | '{')) - i32::from(matches!(c, ')' | ']' | '}'));
            if depth == 0 {
                return i;
            }
        }
    }
    toks.len()
}

/// The parts of `toks` between commas.
fn split(toks: &[Tok]) -> Vec<&[Tok]> {
    let mut out = Vec::new();
    let (mut from, mut depth) = (0, 0i32);
    for (i, t) in toks.iter().enumerate() {
        match t {
            Tok::Sign('(' | '[' | '{') => depth += 1,
            Tok::Sign(')' | ']' | '}') => depth -= 1,
            Tok::Sign(',') if depth == 0 => {
                out.push(&toks[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    if from < toks.len() {
        out.push(&toks[from..]);
    }
    out
}

impl<'t> Reader<'t> {
    fn args(toks: &'t [Tok]) -> Vec<Arg<'t>> {
        split(toks).into_iter().map(|a| match a {
            [Tok::Name(n), Tok::Sign('=' | ':'), rest @ ..] if !n.contains('.') => (Some(n.as_str()), rest),
            a => (None, a),
        }).collect()
    }

    /// A string with its filled-in parts as far as they are known.
    fn filled(&self, t: &str, depth: usize) -> String {
        if !t.contains(OPEN) {
            return t.to_string();
        }
        let mut out = String::new();
        let mut rest = t;
        while let Some(i) = rest.find(OPEN) {
            out.push_str(&rest[..i]);
            let end = rest[i..].find(CLOSE).map_or(rest.len(), |e| i + e);
            let inner = &rest[i + OPEN.len_utf8()..end];
            // f'{name:>10}', f'{name!r}'
            let inner = inner.split([':', '!']).next().unwrap_or(inner);
            let toks = Lexer { chars: inner.chars().collect(), at: 0, lang: self.lang, out: Vec::new(), depth: 0 }.all();
            let v = if depth > 6 { Val::Unknown } else { self.value(&toks, depth + 1) };
            out.push_str(&v.word());
            rest = rest.get(end + CLOSE.len_utf8()..).unwrap_or("");
        }
        out + rest
    }

    /// What an expression comes to.
    fn value(&self, toks: &[Tok], depth: usize) -> Val {
        if depth > 12 {
            return Val::Unknown;
        }
        // (`new` alone is a variable: `s.replace(old, new)`.)
        let toks: &[Tok] = match toks {
            [Tok::Name(n), rest @ ..] if matches!(n.as_str(), "await" | "return") && !rest.is_empty() => rest,
            [Tok::Name(n), rest @ ..] if n == "new" && matches!(rest.first(), Some(Tok::Name(_))) => rest,
            _ => toks,
        };
        let (mut left, mut i) = self.term(toks, 0, depth);
        while let Some(t) = toks.get(i) {
            let op = match t {
                Tok::Sign(c) => *c,
                Tok::Line => break,
                // 'a' 'b'
                Tok::Text(_) if self.lang == Lang::Python => ' ',
                _ => return Val::Unknown,
            };
            let from = if op == ' ' { i } else { i + 1 };
            let (right, next) = self.term(toks, from, depth);
            i = next.max(i + 1);
            left = match op {
                '/' if self.lang == Lang::Python => match (&left, &right) {
                    (Val::Unknown, Val::Unknown) => Val::Unknown,
                    // Not known what it lies in: nothing is.
                    (Val::Unknown, _) => Val::Unknown,
                    (Val::Text(a), Val::List(l)) => Val::List(l.iter().map(|b| Val::Text(join(a, &b.word()))).collect()),
                    (Val::List(l), b) => Val::List(l.iter().map(|a| Val::Text(join(&a.word(), &b.word()))).collect()),
                    (a, b) => Val::Text(join(&a.word(), &b.word())),
                },
                '+' | '.' | ' ' => match (&left, &right) {
                    (Val::Unknown, Val::Unknown) => Val::Unknown,
                    (Val::List(a), Val::List(b)) => Val::List(a.iter().chain(b).cloned().collect()),
                    (Val::List(a), _) => Val::List(a.iter().cloned().chain([Val::Unknown]).collect()),
                    (a, b) => Val::Text(a.word() + &b.word()),
                },
                // 'KeToan/%s.csv' % name
                '%' => left.text().map_or(Val::Unknown, |t| Val::Text(["%s", "%d", "%02d", "%i"].iter().fold(t.to_string(), |t, p| t.replace(p, &HOLE.to_string())))),
                // `a if b else c`, `a || b`: the first will do.
                '~' | '?' | '<' | '>' | '|' | '&' => return Val::Unknown,
                _ => return Val::Unknown,
            };
        }
        left
    }

    /// One value and what is called on it; where it ends.
    fn term(&self, toks: &[Tok], at: usize, depth: usize) -> (Val, usize) {
        let mut i = at + 1;
        let mut v = match toks.get(at) {
            Some(Tok::Text(t)) => Val::Text(self.filled(t, depth)),
            Some(Tok::Number(n)) => Val::Text(n.clone()),
            Some(Tok::Sign('(')) => {
                let end = close_of(toks, at);
                i = end + 1;
                let parts = split(&toks[at + 1..end.min(toks.len())]);
                if parts.len() > 1 { Val::List(parts.iter().map(|p| self.value(p, depth + 1)).collect()) } else { self.value(toks.get(at + 1..end).unwrap_or(&[]), depth + 1) }
            }
            Some(Tok::Sign('[')) => {
                let end = close_of(toks, at);
                i = end + 1;
                Val::List(split(toks.get(at + 1..end).unwrap_or(&[])).iter().map(|p| self.value(p, depth + 1)).collect())
            }
            // *args, ...args
            Some(Tok::Sign('*' | '.')) => return (Val::Unknown, toks.len().min(at + 2)),
            Some(Tok::Name(n)) => {
                if matches!(toks.get(i), Some(Tok::Sign('('))) {
                    let end = close_of(toks, i);
                    let args = Self::args_of(toks.get(i + 1..end).unwrap_or(&[]));
                    let v = self.called(n, None, &args, depth);
                    i = end + 1;
                    v
                } else {
                    self.var(n).unwrap_or(Val::Unknown)
                }
            }
            _ => Val::Unknown,
        };
        // What is called on it, picked out of it.
        while let Some(t) = toks.get(i) {
            match t {
                Tok::Name(n) if n.starts_with('.') => {
                    // `.parent.parent`, `.parent.joinpath(`
                    let (front, last) = n.rsplit_once('.').unwrap_or(("", n));
                    v = picked(v, front);
                    if matches!(toks.get(i + 1), Some(Tok::Sign('('))) {
                        let end = close_of(toks, i + 1);
                        let args = Self::args_of(toks.get(i + 2..end).unwrap_or(&[]));
                        v = self.called(last, Some(&v), &args, depth);
                        i = end + 1;
                    } else {
                        v = property(&v, last);
                        i += 1;
                    }
                }
                Tok::Sign('[') => {
                    let end = close_of(toks, i);
                    // Dir['data/*'], list[0]
                    v = match (&v, toks.get(i + 1)) {
                        (Val::List(l), Some(Tok::Number(k))) if end == i + 2 => k.parse::<usize>().ok().and_then(|k| l.get(k).cloned()).unwrap_or(Val::Unknown),
                        // sys.argv[1:]
                        (Val::List(l), Some(Tok::Number(k))) if end == i + 3 && toks.get(i + 2) == Some(&Tok::Sign(':')) => Val::List(l.iter().skip(k.parse().unwrap_or(0)).cloned().collect()),
                        (Val::Unknown, Some(Tok::Text(t))) if matches!(toks.get(i.wrapping_sub(1)), Some(Tok::Name(n)) if n == "Dir") => Val::List(vec![Val::Text(self.filled(t, depth))]),
                        _ => Val::Unknown,
                    };
                    i = end + 1;
                }
                _ => break,
            }
        }
        (v, i)
    }

    fn args_of(toks: &[Tok]) -> Vec<Arg<'_>> {
        Reader::args(toks)
    }

    /// A variable, or what is picked out of one (`p.parent.parent`).
    fn var(&self, n: &str) -> Option<Val> {
        // From the longest known beginning on: `p` of `p.parent.parent`.
        let mut of = n;
        for _ in 0..12 {
            if let Some(v) = self.vars.get(of) {
                return Some(picked(v.clone(), &n[of.len()..]));
            }
            of = of.rsplit_once('.')?.0;
        }
        None
    }

    /// What a function gives back, for those that make paths and words. `on`:
    /// the value it is called on, when that is none with a name.
    fn called(&self, name: &str, on: Option<&Val>, args: &[Arg], depth: usize) -> Val {
        let (of, f) = name.rsplit_once('.').unwrap_or(("", name));
        let on = on.cloned().or_else(|| self.var(of));
        let arg = |i: usize| args.get(i).map_or(Val::Unknown, |(_, t)| self.value(t, depth + 1));
        let all = || args.iter().filter(|(n, _)| n.is_none()).map(|(_, t)| self.value(t, depth + 1)).collect::<Vec<_>>();
        let joined = |parts: Vec<Val>| -> Val {
            let mut out = vec![String::new()];
            for (k, p) in parts.iter().enumerate() {
                let next = match p {
                    Val::Unknown if k == 0 => return Val::Unknown,
                    Val::List(_) => p.paths(),
                    p => vec![p.word()],
                };
                out = out.iter().flat_map(|a| next.iter().map(move |b| join(a, b))).take(60).collect();
            }
            if let [one] = &out[..] { Val::Text(one.clone()) } else { Val::List(out.into_iter().map(Val::Text).collect()) }
        };
        let under = |what: &str| -> Val {
            let dirs = on.as_ref().filter(|v| **v != Val::Unknown).map_or_else(|| arg(0).paths(), Val::paths);
            Val::List(dirs.iter().map(|d| Val::Text(join(d, what))).collect())
        };
        match f {
            "Path" | "PurePath" | "WindowsPath" | "PosixPath" => if args.is_empty() { Val::Text(".".into()) } else { joined(all()) },
            "join" | "Join" => match (&on, arg(0)) {
                // ' '.join(['git', 'push']), ['git', 'push'].join(' ')
                (Some(Val::Text(sep)), Val::List(l)) => Val::Text(l.iter().map(Val::word).collect::<Vec<_>>().join(sep)),
                (Some(Val::List(l)), sep) => Val::Text(l.iter().map(Val::word).collect::<Vec<_>>().join(sep.text().unwrap_or(","))),
                _ => joined(all()),
            },
            "resolve" | "absolute" | "abspath" | "realpath" | "normpath" | "normalize" | "expanduser" | "expandvars" | "fspath" | "str" | "String" | "fileURLToPath" | "strip" | "trim" | "toString" | "as_posix" | "to_s" | "decode" | "encode" | "expand_path" | "realpathSync" | "chomp" => match on {
                Some(v) if v != Val::Unknown => v,
                _ if f == "resolve" => joined(all()),
                _ => arg(0),
            },
            "URL" => arg(1).text().map(|s| parent(s)).map_or(Val::Unknown, |d| Val::Text(join(&d, &arg(0).word()))),
            "dirname" | "Dir" => arg(0).text().map_or(Val::Unknown, |p| Val::Text(parent(p))),
            "joinpath" => joined(on.into_iter().chain(all()).collect()),
            "with_name" | "with_stem" => match on { Some(Val::Text(p)) => Val::Text(join(&parent(&p), &arg(0).word())), _ => Val::Unknown },
            "with_suffix" => match on { Some(Val::Text(p)) => Val::Text(format!("{}{}", p.rsplit_once('.').map_or(p.as_str(), |(s, _)| s), arg(0).word())), _ => Val::Unknown },
            "cwd" | "getcwd" | "pwd" => Val::Text(".".into()),
            // Path.home(), os.homedir()
            "home" | "homedir" if f == "homedir" || of.ends_with("Path") => dirs::home_dir().map_or(Val::Unknown, |h| Val::Text(h.to_string_lossy().into_owned())),
            // A file or a folder for a moment lies where all of them do.
            "NamedTemporaryFile" | "mkdtemp" | "mktemp" | "TemporaryDirectory" | "mkdtempSync" => {
                let dir = args.iter().find(|(n, _)| *n == Some("dir")).map(|(_, t)| self.value(t, depth + 1));
                match (dir, arg(0)) {
                    (Some(d), _) => joined(vec![d, Val::Text(PASSING.into())]),
                    (None, Val::Text(p)) if f == "mkdtempSync" && p.contains(['/', '\\']) => Val::Text(p),
                    _ => Val::Text(join(&std::env::temp_dir().to_string_lossy(), PASSING)),
                }
            }
            "gettempdir" | "tmpdir" => Val::Text(std::env::temp_dir().to_string_lossy().into_owned()),
            "format" => match on { Some(Val::Text(t)) => Val::Text(holes(&t)), _ => Val::Unknown },
            "replace" | "lower" | "upper" | "toLowerCase" => Val::Unknown,
            "glob" | "iglob" | "rglob" | "globSync" | "sync" => match &on {
                Some(v) if *v != Val::Unknown => under(&format!("{}{}", if f == "rglob" { "**/" } else { "" }, arg(0).word())),
                _ => match arg(0) { Val::Text(p) => Val::List(vec![Val::Text(p)]), v => v },
            },
            // Names without their folder.
            "listdir" | "readdirSync" | "readdir" | "children" | "entries" => Val::List(vec![Val::Text("*".into())]),
            "iterdir" | "scandir" => under("*"),
            "walk" => under("**"),
            // process.argv.slice(2)
            "slice" if matches!(on, Some(Val::List(_))) => {
                let from = args.first().map_or(0, |(_, t)| if let [Tok::Number(k)] = t { k.parse().unwrap_or(0) } else { 0 });
                if let Some(Val::List(l)) = on { Val::List(l.into_iter().skip(from).collect()) } else { Val::Unknown }
            }
            "list" | "sorted" | "set" | "reversed" | "tuple" | "from" | "filter" | "slice" => match on { Some(v) if matches!(v, Val::List(_)) => v, _ => arg(0) },
            // shlex.split('git push')
            "split" => {
                let words = |t: &str| Val::List(t.split_whitespace().map(|w| Val::Text(w.to_string())).collect());
                match on {
                    // 'a: any\nb'.split('\n')
                    Some(Val::Text(t)) => match args.first() {
                        Some((None, [Tok::Text(by)])) if !by.is_empty() && by != " " => Val::List(t.split(by.as_str()).map(|w| Val::Text(w.to_string())).collect()),
                        _ => words(&t),
                    },
                    None if matches!(of, "" | "shlex") => arg(0).text().map_or(Val::Unknown, words),
                    // (What a file holds: the argument is only what it is cut at.)
                    _ => Val::Unknown,
                }
            }
            _ => Val::Unknown,
        }
    }

    // -------------------------------------------------------------- reading

    fn statements(&mut self) {
        let toks = self.toks;
        let mut i = 0;
        while i < toks.len() {
            let begins = i == 0 || matches!(&toks[i - 1], Tok::Line | Tok::Sign(';' | '{' | '}' | ':' | '(')) || matches!(&toks[i - 1], Tok::Name(n) if matches!(n.as_str(), "const" | "let" | "var" | "my" | "our" | "local" | "global" | "export" | "final" | "static"));
            match &toks[i] {
                Tok::Shell(t) => {
                    let t = self.filled(t, 0);
                    self.start(t, None, false);
                }
                Tok::Name(n) if matches!(n.as_str(), "for" | "foreach") => self.each(i),
                Tok::Name(n) => {
                    if begins {
                        self.assigned(n, i);
                    }
                    self.call(n, i);
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// The end of the statement that goes on at `at`.
    fn end(&self, at: usize) -> usize {
        let mut depth = 0i32;
        for (i, t) in self.toks.iter().enumerate().skip(at) {
            match t {
                Tok::Sign('(' | '[' | '{') => depth += 1,
                Tok::Sign(')' | ']' | '}') if depth == 0 => return i,
                Tok::Sign(')' | ']' | '}') => depth -= 1,
                // A chain may go on in the next line: `\n  .save(x)`.
                Tok::Line if depth == 0 && !matches!(self.toks.get(i + 1), Some(Tok::Name(n)) if n.starts_with('.')) => return i,
                Tok::Sign(';') if depth == 0 => return i,
                _ => {}
            }
        }
        self.toks.len()
    }

    /// `p = 'x'`, `p: str = 'x'`, `const p = 'x'`, `p += 'x'`, `p[3] = 'x'`.
    fn assigned(&mut self, name: &str, i: usize) {
        let toks = self.toks;
        let (from, adds) = match (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3)) {
            (Some(Tok::Sign('=')), ..) => (i + 2, false),
            (Some(Tok::Sign('±')), ..) => (i + 2, true),
            (Some(Tok::Sign(':')), Some(Tok::Name(_)), Some(Tok::Sign('='))) => (i + 4, false),
            // One of a list, a field: d['a']['b'] = 'x'
            (Some(Tok::Sign('[')), ..) => {
                let mut at = i + 1;
                while toks.get(at) == Some(&Tok::Sign('[')) {
                    at = close_of(toks, at) + 1;
                }
                if matches!(toks.get(at), Some(Tok::Sign('=' | '±'))) {
                    let words = at + 1..self.end(at + 1);
                    let v = self.value(toks.get(words.clone()).unwrap_or(&[]), 0);
                    if let (Some(Val::List(l)), [Tok::Number(k), Tok::Sign(']'), Tok::Sign('='), ..]) = (self.vars.get_mut(name), &toks[i + 2..]) {
                        if let Some(w) = k.parse::<usize>().ok().and_then(|k| l.get_mut(k)) {
                            *w = v;
                        }
                    }
                    self.given.entry(name.to_string()).or_default().push(words);
                }
                return;
            }
            _ => return,
        };
        let part = from..self.end(from).max(from);
        let words = toks.get(part.clone()).unwrap_or(&[]);
        // (A number is counted up.)
        let v = if adds && matches!(words, [Tok::Number(_)]) { Val::Unknown } else { self.value(words, 0) };
        let v = match (self.vars.get(name).filter(|_| adds), v) {
            (None, v) if !adds => Some(v),
            (Some(Val::List(a)), Val::List(b)) => Some(Val::List(a.iter().cloned().chain(b).collect())),
            (Some(Val::Text(a)), b) => Some(Val::Text(a.clone() + &b.word())),
            _ => None,
        };
        self.vars.extend(v.map(|v| (name.to_string(), v)));
        // `s = s.replace(…)` goes on with what was in it.
        let goes_on = adds || words.iter().any(|t| matches!(t, Tok::Name(n) if n.strip_prefix(name).is_some_and(|r| r.is_empty() || r.starts_with('.'))));
        let given = self.given.entry(name.to_string()).or_default();
        if !goes_on {
            given.clear();
        }
        given.push(part);
    }

    /// The texts an expression puts together, each with the words it takes the
    /// place of ("" for none): `s.replace('a', 'b') + 'c'`. `seen`: variables that
    /// were looked into already.
    fn pieces(&self, toks: &[Tok], depth: usize, seen: &mut Vec<String>, out: &mut Vec<(String, String)>) {
        let mut i = 0;
        while let Some(t) = toks.get(i).filter(|_| out.len() < 300 && depth < 30) {
            let before = i.checked_sub(1).map(|k| &toks[k]);
            i += 1;
            let next = toks.get(i);
            match t {
                // `'x' in s`, `s == 'x'`: it is only asked for.
                Tok::Text(_) if next == Some(&Tok::Sign('~')) || before == Some(&Tok::Sign('~')) || matches!(next, Some(Tok::Name(n)) if n == "in" || n == "not") => {}
                // {'old': 'new'}, not `a ? 'x' : 'y'`
                Tok::Text(t) if next == Some(&Tok::Sign(':')) && before != Some(&Tok::Sign('?')) => out.push((self.filled(t, 0), String::new())),
                Tok::Text(t) => out.push((String::new(), self.filled(t, 0))),
                Tok::Name(n) if next != Some(&Tok::Sign('(')) => self.put_in(n, depth, seen, out),
                Tok::Name(n) => {
                    let (of, f) = n.rsplit_once('.').unwrap_or(("", n.as_str()));
                    self.put_in(of, depth, seen, out);
                    let changes = matches!(f, "replace" | "replaceAll" | "sub" | "subn" | "gsub" | "str_replace" | "preg_replace");
                    // (Any other call may give back what it is given.)
                    if !changes && !ONLY_ASK.contains(&f) {
                        continue;
                    }
                    let end = close_of(toks, i);
                    let args = if changes { Self::args_of(toks.get(i + 1..end).unwrap_or(&[])) } else { Vec::new() };
                    i = end + 1;
                    if changes {
                        // PATTERN.sub('new', s) has its old words elsewhere.
                        let old = usize::from(!(self.lang == Lang::Python && f.starts_with("sub") && of.rsplit('.').next() != Some("re")));
                        let all = |k: usize| args.get(k).map(|(_, t)| self.value(t, 0).paths()).unwrap_or_default();
                        // for a, b in [(…), (…)]: s = s.replace(a, b)
                        let (olds, news) = (all(0), all(1));
                        if old == 1 && olds.len() > 1 && olds.len() == news.len() {
                            out.extend(olds.into_iter().zip(news));
                            continue;
                        }
                        let words = |k: usize| Some(all(k).join("\n")).filter(|t| !t.is_empty());
                        let mut new = words(old);
                        if new.is_none() {
                            let mut more = Vec::new();
                            self.pieces(args.get(old).map_or(&[][..], |(_, t)| *t), depth + 1, seen, &mut more);
                            new = Some(more.into_iter().map(|(_, n)| n).filter(|n| !n.is_empty()).collect::<Vec<_>>().join("\n"));
                        }
                        // (/x: number/g is known by its words.)
                        let gone = words(0).filter(|_| old == 1).map(|t| t.strip_prefix('/').and_then(|r| r.rsplit_once('/')).filter(|_| matches!(args.first(), Some((_, [Tok::Number(_)])))).map_or(t.clone(), |(r, _)| r.to_string()));
                        out.push((gone.unwrap_or_default(), new.unwrap_or_default()));
                        for (_, t) in args.iter().skip(old + 1) {
                            self.pieces(t, depth + 1, seen, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The same of what a variable holds.
    fn put_in(&self, name: &str, depth: usize, seen: &mut Vec<String>, out: &mut Vec<(String, String)>) {
        let mut of = name;
        while !self.given.contains_key(of) {
            let Some((front, _)) = of.rsplit_once('.') else { return };
            of = front;
        }
        if seen.iter().any(|s| s == of) {
            return;
        }
        seen.push(of.to_string());
        for r in self.given.get(of).into_iter().flatten() {
            self.pieces(self.toks.get(r.clone()).unwrap_or(&[]), depth + 1, seen, out);
        }
    }

    /// `words` are written into the file `to`.
    fn fill(&mut self, to: Option<Val>, words: Option<&[Tok]>, adds: bool) {
        let Some(words) = words else { return };
        for raw in to.map(|v| v.paths()).unwrap_or_default().iter().map(|p| told(p)) {
            if raw.trim().is_empty() || raw.contains('\n') || raw.chars().count() > 400 || self.done.puts.len() > 50 {
                continue;
            }
            let Some((path, some)) = file(&raw, Dialect::PowerShell, self.here) else { continue };
            let ending = raw.rsplit(['/', '\\']).next().and_then(|n| n.rsplit_once('.')).map_or("", |(_, e)| e);
            let path = if some { path.with_file_name(format!("*.{ending}")) } else { path };
            let text = self.value(words, 0).text().filter(|t| !t.contains(HOLE)).map(str::to_string);
            let mut pairs = Vec::new();
            if text.is_none() {
                self.pieces(words, 0, &mut Vec::new(), &mut pairs);
                pairs.iter_mut().for_each(|(old, new)| (*old, *new) = (told(old), told(new)));
            }
            if text.is_some() || !pairs.is_empty() {
                self.done.puts.push(Filled { path, text, adds, pairs });
            }
        }
    }

    /// The file the call of `name` at `i` opens, and whether what is written goes
    /// behind what it holds: `open('a.ts', 'a')`, `Path('a.ts').open('w')`.
    fn opened(&self, name: &str, i: usize, args: &[Arg]) -> Option<(String, bool)> {
        let on = if name.ends_with(".open") { self.receiver(name, i).filter(|v| v.text().is_some()) } else { None };
        let mode = usize::from(on.is_none());
        let path = on.or_else(|| args.first().map(|(_, t)| self.value(t, 0)))?.text()?.to_string();
        let adds = args.iter().enumerate().any(|(k, (n, t))| (n.is_none() && k == mode || matches!(n, Some("mode" | "flags"))) && matches!(t, [Tok::Text(m)] if m.starts_with('a')));
        Some((path, adds))
    }

    /// ... that `open(…)` opens right in front of the `.write` at `i`.
    fn opened_before(&self, i: usize) -> Option<(String, bool)> {
        let toks = self.toks;
        let mut depth = 0i32;
        let at = (0..i).rev().find(|k| {
            if let Tok::Sign(c) = &toks[*k] {
                depth += i32::from(matches!(c, ')' | ']' | '}')) - i32::from(matches!(c, '(' | '[' | '{'));
            }
            depth == 0
        })?;
        let Some(Tok::Name(n)) = at.checked_sub(1).map(|k| &toks[k]).filter(|_| toks[at] == Tok::Sign('(')) else { return None };
        if !matches!(n.rsplit('.').next(), Some("open" | "fopen" | "createWriteStream")) {
            return None;
        }
        self.opened(n, at - 1, &Self::args_of(toks.get(at + 1..i - 1).unwrap_or(&[])))
    }

    /// ... that an argument stands for: `f`, `open('a.json', 'w')`.
    fn opened_as(&self, arg: Option<&[Tok]>) -> Option<(String, bool)> {
        match arg? {
            [Tok::Name(n)] => self.docs.iter().rev().find(|(d, ..)| d == n).map(|(_, p, adds)| (p.clone(), *adds)),
            [Tok::Name(n), Tok::Sign('('), args @ .., Tok::Sign(')')] if n == "open" => self.opened(n, 0, &Self::args_of(args)),
            _ => None,
        }
    }

    /// `for p in EXPR:`, `for (const p of EXPR)`, `foreach (EXPR as $p)`.
    fn each(&mut self, i: usize) {
        let toks = self.toks;
        let end = if matches!(toks.get(i + 1), Some(Tok::Sign('('))) {
            close_of(toks, i + 1)
        } else {
            // (`for p in sys.argv[1:]:` has a colon of its own.)
            let mut depth = 0i32;
            let ends = |t: &Tok| {
                depth += i32::from(matches!(t, Tok::Sign('(' | '['))) - i32::from(matches!(t, Tok::Sign(')' | ']')));
                depth <= 0 && (matches!(t, Tok::Line | Tok::Sign(':' | '{')) || matches!(t, Tok::Name(n) if n == "do"))
            };
            toks[i..].iter().position(ends).map_or(toks.len(), |k| i + k)
        };
        let inner = toks.get(i + 1..end).unwrap_or(&[]);
        let Some(k) = inner.iter().position(|t| matches!(t, Tok::Name(n) if matches!(n.as_str(), "in" | "of" | "as"))) else { return };
        let (a, b) = (&inner[..k], &inner[k + 1..]);
        let (names, list) = if matches!(&inner[k], Tok::Name(n) if n == "as") { (b, a) } else { (a, b) };
        let names: Vec<&String> = names.iter().filter_map(|t| if let Tok::Name(n) = t { Some(n) } else { None }).filter(|n| !matches!(n.as_str(), "const" | "let" | "var" | "my")).collect();
        let list = if matches!(list.first(), Some(Tok::Sign('('))) && !matches!(&inner[k], Tok::Name(n) if n == "in") { &list[1..] } else { list };
        // for i, p in enumerate(EXPR)
        let list = match list {
            [Tok::Name(n), Tok::Sign('('), rest @ ..] if n == "enumerate" => &rest[..rest.len().saturating_sub(1)],
            l => l,
        };
        let v = self.value(list, 0);
        // for root, dirs, files in os.walk(d)
        if let ([root, dirs, files], true) = (&names[..], matches!(list.first(), Some(Tok::Name(n)) if n.ends_with("walk"))) {
            self.vars.insert(root.to_string(), v);
            for n in [dirs, files] {
                self.vars.insert(n.to_string(), Val::List(vec![Val::Text("*".into())]));
            }
            return;
        }
        // What each of them holds is some of the whole.
        if !matches!(&inner[k], Tok::Name(n) if n == "as") {
            names.iter().for_each(|n| _ = self.given.insert(n.to_string(), vec![i + k + 2..end]));
        }
        // for old, new in [('a', 'b'), ('c', 'd')]
        if let (Val::List(all), true) = (&v, names.len() > 1) {
            let parts: Vec<&Vec<Val>> = all.iter().filter_map(|p| if let Val::List(l) = p { Some(l).filter(|l| l.len() == names.len()) } else { None }).collect();
            if parts.len() == all.len() && !parts.is_empty() {
                names.iter().enumerate().for_each(|(k, n)| _ = self.vars.insert(n.to_string(), Val::List(parts.iter().map(|p| p[k].clone()).collect())));
                return;
            }
        }
        if let Some(n) = names.last() {
            self.vars.insert(n.to_string(), one_of(v));
        }
    }

    /// The value the name at `i` is called on: a variable, or what stands
    /// in front of `.save(`.
    fn receiver(&self, name: &str, i: usize) -> Option<Val> {
        let (of, _) = name.rsplit_once('.')?;
        if !name.starts_with('.') {
            return self.var(of);
        }
        // Back over `Path('a').parent`, `(BASE / 'x')`. (Never over a chain of
        // hundreds of calls, once for each of them: its value nobody knows.)
        const LONGEST: usize = 30;
        let (mut from, mut parts) = (i, 0);
        while from > 0 {
            parts += 1;
            if parts > LONGEST {
                return None;
            }
            match &self.toks[from - 1] {
                Tok::Sign(')' | ']') => {
                    let mut depth = 0i32;
                    let mut k = from;
                    while k > 0 {
                        k -= 1;
                        if let Tok::Sign(c) = &self.toks[k] {
                            depth += i32::from(matches!(c, ')' | ']' | '}')) - i32::from(matches!(c, '(' | '[' | '{'));
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                    from = k;
                    if matches!(from.checked_sub(1).map(|k| &self.toks[k]), Some(Tok::Name(n)) if !matches!(n.as_str(), "return" | "in" | "if" | "and" | "or" | "not" | "with" | "await" | "print" | "yield")) {
                        from -= 1;
                        if matches!(&self.toks[from], Tok::Name(n) if n.starts_with('.')) {
                            continue;
                        }
                    }
                    break;
                }
                Tok::Text(_) => {
                    from -= 1;
                    break;
                }
                Tok::Name(n) if n.starts_with('.') => from -= 1,
                _ => break,
            }
        }
        (from < i).then(|| picked(self.value(&self.toks[from..i], 0), of))
    }

    /// The statements that bring in a module known here. Looked for once: a
    /// bundle asks for them at every other call.
    fn brought(&self) -> &[Range<usize>] {
        self.brought.get_or_init(|| {
            let known = |t: &Tok| matches!(t, Tok::Text(m) | Tok::Name(m) if [STARTERS, FILERS, PYTHON_STARTERS, SHEETS].iter().any(|l| is_module(m, l)));
            let words = self.toks.iter().enumerate().filter(|(_, t)| matches!(t, Tok::Name(w) if matches!(w.as_str(), "import" | "require" | "use")));
            // `require(…)` and `import(…)` stand between commas, `import a, { b } from` holds some.
            let one = |k: usize| matches!(self.toks.get(k + 1), Some(Tok::Sign('(')));
            words.map(|(k, _)| statement(self.toks, k, one(k))).filter(|r| self.toks[r.clone()].iter().any(known)).collect()
        })
    }

    /// Whether what is called here comes from one of these modules: by its
    /// name (`fs.rm`), by `require('fs').rm`, or because it was taken out of it.
    fn comes_from(&self, name: &str, i: usize, modules: &[&str]) -> bool {
        let (of, f) = name.rsplit_once('.').unwrap_or(("", name));
        let last = of.rsplit('.').next().unwrap_or("");
        if is_module(last, modules) || last == "promises" && modules.contains(&"fs") {
            return true;
        }
        // Its import: a module's name in a string or a word near the name.
        let named = |t: &Tok| matches!(t, Tok::Text(m) | Tok::Name(m) if is_module(m, modules));
        if name.starts_with('.') {
            return self.toks[i.saturating_sub(6)..i].iter().any(named);
        }
        let taken = if of.is_empty() { f } else { of };
        self.brought().iter().any(|r| r.clone().any(|k| k != i && matches!(&self.toks[k], Tok::Name(x) if x == taken)) && self.toks[r.clone()].iter().any(named))
    }

    fn path(&mut self, role: Role, raw: &str, below: bool) -> Option<&mut Effect> {
        let raw = &told(raw);
        let gone = raw.trim().is_empty() || raw.contains('\n') || raw.chars().count() > 400;
        let found = if gone { None } else { file(raw, Dialect::PowerShell, self.here) };
        let Some((path, some)) = found else {
            self.done.unseen |= raw.contains(UNKNOWN) && !matches!(role, Role::Reads);
            return None;
        };
        self.done.files.push(Effect { role, path, below, some, hidden: true, ..Default::default() });
        self.done.files.last_mut()
    }

    /// Whether nothing but questions is put to the databases it opens.
    fn only_selects(&self) -> bool {
        static CHANGES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:insert|update|delete|create|drop|alter|replace|vacuum|attach|reindex)\b|\bpragma\b[^;]*=").expect("sql"));
        self.toks.iter().enumerate().all(|(i, t)| match t {
            Tok::Text(s) => !CHANGES.is_match(s),
            Tok::Name(n) if matches!(n.as_str(), "execute" | "executemany") => matches!(self.toks.get(i + 2), Some(Tok::Text(_))),
            Tok::Name(n) => !matches!(n.as_str(), "commit" | "executescript" | "backup" | "deserialize" | "load_extension"),
            _ => true,
        })
    }

    fn does(&mut self, role: Role, v: Option<Val>, below: bool) {
        let paths = v.as_ref().map(Val::paths).unwrap_or_default();
        self.done.unseen |= paths.is_empty() && !matches!(role, Role::Reads);
        // It deletes something, only not what: enough for "no file is deleted".
        if let (true, Role::Deletes, Some(here)) = (paths.is_empty(), role, self.here) {
            self.done.files.push(Effect { role, path: here.to_path_buf(), some: true, ..Default::default() });
        }
        for p in paths {
            self.path(role, &p, below);
        }
    }

    fn start(&mut self, text: String, dir: Option<String>, words: bool) {
        let (text, dir) = (told(&text), dir.map(|d| told(&d)));
        if !text.trim_matches([UNKNOWN, ' ']).is_empty() && self.done.starts.len() < 200 {
            self.done.starts.push(Started { text, dir, words });
        }
    }

    /// A command from its words, each kept together.
    fn start_words(&mut self, words: &[Val], dir: Option<String>) {
        let quoted: Vec<String> = words.iter().map(Val::word).map(|w| if w.is_empty() || w.contains(|c: char| c.is_whitespace() || "'\"$`\\&|;<>()*?#~".contains(c)) { format!("'{}'", w.replace('\'', r"'\''")) } else { w }).collect();
        if words.first().and_then(Val::text).is_some() {
            self.start(quoted.join(" "), dir, true);
        }
    }

    /// The name at `i`, when it is called: `f(…)`, in Ruby and Perl `f …`.
    fn call(&mut self, name: &str, i: usize) {
        let toks = self.toks;
        let args: Vec<Arg<'t>> = match toks.get(i + 1) {
            Some(Tok::Sign('(')) => Self::args(toks.get(i + 2..close_of(toks, i + 1)).unwrap_or(&[])),
            Some(Tok::Text(_) | Tok::Name(_) | Tok::Sign('[')) if matches!(self.lang, Lang::Ruby | Lang::Perl) => Self::args(toks.get(i + 1..self.end(i + 1)).unwrap_or(&[])),
            _ => return,
        };
        let f = name.rsplit('.').next().unwrap_or(name).to_string();
        let of = name.rsplit_once('.').map_or("", |(o, _)| o).to_string();
        // lines.insert(3, 'x')
        if matches!(f.as_str(), "append" | "insert" | "extend" | "push" | "unshift" | "splice") && !of.is_empty() && toks.get(i + 1) == Some(&Tok::Sign('(')) {
            self.given.entry(of.clone()).or_default().push(i + 2..close_of(toks, i + 1));
            let mut new: Vec<Val> = args.iter().map(|(_, t)| self.value(t, 0)).collect();
            if let Some(Val::List(l)) = self.vars.get_mut(&of) {
                let at = match (f.as_str(), args.first()) {
                    ("insert", Some((_, [Tok::Number(k)]))) => k.parse().unwrap_or(l.len()).min(l.len()),
                    ("unshift", _) => 0,
                    _ => l.len(),
                };
                let skip = match f.as_str() {
                    "insert" => 1,
                    "splice" => 2,
                    _ => 0,
                };
                new = new.into_iter().skip(skip).collect();
                if f == "extend" {
                    new = new.into_iter().flat_map(|v| if let Val::List(l) = v { l } else { vec![Val::Unknown] }).collect();
                }
                drop(l.splice(at..at, new));
            }
        }
        self.opens(&f, name, i, &args);
        self.loops(&f, name, i, &args);
        if !self.starts(&f, &of, name, i, &args) {
            self.touches(&f, &of, name, i, &args);
        }
    }

    /// `wb = xw.Book('gia.xlsx')`, `with app.books.open('gia.xlsx') as wb:`
    fn opens(&mut self, f: &str, name: &str, i: usize, args: &[Arg<'t>]) {
        if !matches!(f, "Open" | "open" | "Book" | "load_workbook" | "Document" | "Presentation" | "openSync" | "fopen" | "createWriteStream") {
            return;
        }
        let toks = self.toks;
        let Some((path, adds)) = self.opened(name, i, args) else { return };
        let behind = close_of(toks, i + 1);
        let named = match (toks.get(behind + 1), toks.get(behind + 2)) {
            (Some(Tok::Name(a)), Some(Tok::Name(n))) if a == "as" => Some(n.clone()),
            _ => match (i.checked_sub(2).and_then(|k| toks.get(k)), i.checked_sub(1).and_then(|k| toks.get(k))) {
                (Some(Tok::Name(n)), Some(Tok::Sign('='))) => Some(n.clone()),
                _ => None,
            },
        };
        self.docs.extend(named.map(|n| (n, path, adds)));
    }

    /// `list.forEach(p => …)`, `Dir.glob('x').each { |p| … }`.
    fn loops(&mut self, f: &str, name: &str, i: usize, args: &[Arg<'t>]) {
        if !matches!(f, "forEach" | "map") {
            return;
        }
        let Some(v) = self.receiver(name, i).filter(|v| matches!(v, Val::List(_))) else { return };
        let given = args.first().and_then(|(_, t)| t.iter().find_map(|t| if let Tok::Name(n) = t { Some(n.clone()) } else { None }).filter(|n| n != "async" && n != "function"));
        if let Some(n) = given {
            self.vars.insert(n, one_of(v));
        }
    }

    /// Whether the call starts another program.
    fn starts(&mut self, f: &str, of: &str, name: &str, i: usize, args: &[Arg<'t>]) -> bool {
        let vals: Vec<Val> = args.iter().filter(|(n, _)| n.is_none()).map(|(_, t)| self.value(t, 0)).collect();
        // cwd='web', { cwd: 'web' }
        let dir = args.iter().find(|(n, _)| *n == Some("cwd")).map(|(_, t)| *t).or_else(|| args.iter().find_map(|(_, t)| t.windows(2).position(|w| matches!(w, [Tok::Name(n), Tok::Sign(':')] if n == "cwd")).map(|k| &t[k + 2..]))).and_then(|t| {
            let t = &t[..t.iter().position(|t| matches!(t, Tok::Sign(',' | '}'))).unwrap_or(t.len())];
            self.value(t, 0).text().map(str::to_string)
        });
        let first = vals.first().cloned().unwrap_or(Val::Unknown);
        let is_list = matches!(&first, Val::List(l) if l.first().is_some_and(|w| w.text().is_some()));
        let one = |r: &mut Self| match &first {
            Val::List(l) => r.start_words(l, dir.clone()),
            Val::Text(t) => r.start(t.clone(), dir.clone(), false),
            Val::Unknown => {}
        };
        match f {
            // Python
            "system" | "popen" | "getoutput" | "getstatusoutput" | "create_subprocess_shell" | "shell_exec" | "passthru" | "proc_open" | "execaCommand" | "execaCommandSync" if vals.len() <= 1 || self.lang != Lang::Ruby && self.lang != Lang::Perl => one(self),
            "run" | "call" | "check_call" | "check_output" | "Popen" if is_list || self.lang == Lang::Python && self.comes_from(name, i, PYTHON_STARTERS) => one(self),
            "create_subprocess_exec" => self.start_words(&vals, dir),
            "execv" | "execvp" | "execvpe" | "spawnv" | "spawnvp" if self.lang == Lang::Python => {
                if let Some(Val::List(l)) = vals.iter().rev().find(|v| matches!(v, Val::List(_))) {
                    self.start_words(&l.clone(), dir);
                }
            }
            "execl" | "execlp" | "spawnl" | "spawnlp" if self.lang == Lang::Python => self.start_words(vals.get(1..).unwrap_or(&[]), dir),
            // JavaScript
            "execSync" => one(self),
            "exec" if self.lang == Lang::Js => {
                if !self.comes_from(name, i, STARTERS) {
                    return false;
                }
                one(self);
            }
            "spawn" | "spawnSync" | "execFile" | "execFileSync" | "execa" | "execaSync" | "fork" | "Command" | "CommandContext" | "Start" if matches!(self.lang, Lang::Js | Lang::Other) => match (&first, vals.get(1)) {
                (Val::List(l), _) => self.start_words(&l.clone(), dir),
                // Go: exec.Command("git", "push")
                (_, _) if f.starts_with("Command") && self.lang == Lang::Other => self.start_words(vals.get(usize::from(f == "CommandContext")..).unwrap_or(&[]), dir),
                (p, Some(Val::List(l))) => self.start_words(&std::iter::once(p.clone()).chain(l.iter().cloned()).collect::<Vec<_>>(), dir),
                // Deno.Command('git', { args: ['push'] })
                (p, _) => {
                    let list = args.get(1).and_then(|(_, t)| t.windows(2).position(|w| matches!(w, [Tok::Name(n), Tok::Sign(':')] if n == "args")).map(|k| self.term(t, k + 2, 0).0));
                    let more = if let Some(Val::List(l)) = list { l } else { Vec::new() };
                    self.start_words(&std::iter::once(p.clone()).chain(more).collect::<Vec<_>>(), dir);
                }
            },
            // Ruby, Perl, PHP: a line, or the words one by one.
            "system" | "exec" | "spawn" | "popen" | "capture2" | "capture2e" | "capture3" | "sh" if matches!(self.lang, Lang::Ruby | Lang::Perl | Lang::Php) => {
                let words: Vec<Val> = vals.iter().take_while(|v| matches!(v, Val::Text(_) | Val::List(_))).flat_map(|v| if let Val::List(l) = v { l.clone() } else { vec![v.clone()] }).collect();
                if words.len() > 1 { self.start_words(&words, dir) } else { one(self) }
            }
            "execute" if of == "os" => one(self),
            _ => return false,
        }
        true
    }

    /// The program works with archives.
    fn packs(&self) -> bool {
        self.toks.iter().any(|t| matches!(t, Tok::Name(n) if ["zipfile", "tarfile", "ZipFile", "TarFile", "py7zr", "rarfile"].iter().any(|m| n.starts_with(m))))
    }

    /// What the call does to files.
    fn touches(&mut self, f: &str, of: &str, name: &str, i: usize, args: &[Arg<'t>]) {
        let vals: Vec<Val> = args.iter().filter(|(n, _)| n.is_none()).map(|(_, t)| self.value(t, 0)).collect();
        let keyed = |r: &Self, names: &[&str]| args.iter().find(|(n, _)| n.is_some_and(|n| names.contains(&n))).map(|(_, t)| r.value(t, 0));
        let arg = |i: usize| vals.get(i).cloned();
        let words = |i: usize| args.iter().filter(|(n, _)| n.is_none()).nth(i).map(|(_, t)| *t);
        let last = of.rsplit('.').next().unwrap_or("");
        let on = self.receiver(name, i).filter(|v| matches!(v, Val::Text(_)));
        let fs = |r: &Self| r.comes_from(name, i, FILERS) || matches!(r.lang, Lang::Php | Lang::Perl) && of.is_empty();
        // shell.rm('-rf', 'data')
        let plain: Vec<Val> = vals.iter().filter(|v| !v.text().is_some_and(|t| t.starts_with('-'))).cloned().collect();
        match f {
            "open" if self.lang == Lang::Js && !fs(self) => {}
            "open" | "openSync" | "OpenFile" | "fopen" | "ZipFile" | "TarFile" | "new" if f != "new" || last == "File" => {
                if self.lang == Lang::Perl && f == "open" {
                    return self.perl_open(&vals);
                }
                let (path, mode) = if let (Some(p), true) = (&on, f == "open") { (Some(p.clone()), arg(0)) } else { (arg(0).or_else(|| keyed(self, &["file", "name"])), arg(1)) };
                let mode = keyed(self, &["mode", "flags"]).or(mode);
                match mode.as_ref().map(|m| m.text()) {
                    Some(Some(m)) if m.contains(['w', 'a', 'x', '+']) => self.does(Role::Writes, path, false),
                    Some(None) if f != "OpenFile" => self.does(Role::Maybe, path, false),
                    _ if f == "OpenFile" => self.does(Role::Maybe, path, false),
                    _ => self.does(Role::Reads, path, false),
                }
            }
            "write_text" | "write_bytes" | "touch" if on.is_some() || f != "touch" => {
                self.fill(on.clone(), words(0), false);
                self.does(Role::Writes, on, false);
            }
            "unlink" | "rmdir" if on.is_some() => self.does(Role::Deletes, on, false),
            "unlink" | "unlinkSync" | "unlink_missing" => self.does(Role::Deletes, arg(0), false),
            "delete" | "delete!" if last == "File" => self.does(Role::Deletes, arg(0), false),
            "rmtree" | "remove_tree" | "rm_rf" | "rm_r" | "rm_f" | "removeSync" | "emptyDir" | "emptyDirSync" | "rmSync" | "rmdirSync" | "RemoveAll" | "send2trash" | "rimraf" | "rimrafSync" | "removedirs" | "remove_dir" | "remove_entry" | "deltree" => self.does(Role::Deletes, plain.first().cloned().or(on), true),
            "rm" | "remove" | "rmdir" | "Remove" | "del" | "trash" | "deleteSync" if fs(self) || matches!(f, "deleteSync") => self.does(Role::Deletes, plain.first().cloned(), f != "rmdir" && f != "remove" || last.starts_with("fs")),
            "rename" | "replace" | "move" if on.is_some() && vals.len() == 1 => self.moved(on, arg(0)),
            "rename" | "renames" | "replace" | "renameSync" | "move" | "moveSync" | "mv" | "Rename" if fs(self) || matches!(f, "renameSync" | "moveSync") => self.moved(plain.first().cloned(), plain.get(1).cloned()),
            "copyfile" | "copy2" | "copytree" | "copyFileSync" | "copyFile" | "cpSync" | "copySync" | "cp_r" | "copy_file" | "copyfileobj" => self.copied(plain.first().cloned(), plain.get(1).cloned()),
            "copy" | "cp" if fs(self) => self.copied(plain.first().cloned(), plain.get(1).cloned()),
            "makedirs" | "mkdir" | "mkdirSync" | "mkdir_p" | "Mkdir" | "MkdirAll" | "ensureDir" | "ensureDirSync" | "mkdirs" => {
                let from = self.done.files.len();
                self.does(Role::Writes, on.or_else(|| plain.first().cloned()), false);
                self.done.files[from..].iter_mut().for_each(|e| e.folder = true);
            }
            // XLSX.writeFile(book, 'so.xlsx'), also under another name.
            "writeFile" | "writeFileSync" | "writeFileXLSX" | "writeXLSX" if !of.contains('.') && self.comes_from(name, i, SHEETS) => self.does(Role::Writes, arg(1), false),
            "writeFile" | "writeFileSync" | "appendFile" | "appendFileSync" | "outputFile" | "outputFileSync" | "writeJson" | "writeJsonSync" | "writeJSON" | "outputJson" | "outputJsonSync" | "createWriteStream" | "writeTextFile" | "writeTextFileSync" | "WriteFile" | "Create" | "file_put_contents" | "binwrite" => {
                let to = arg(0).or(on);
                self.fill(to.clone(), words(1).filter(|_| f != "createWriteStream"), f.starts_with("append"));
                self.does(Role::Writes, to, false);
            }
            "write" if matches!(last, "File" | "IO" | "Bun") => {
                self.fill(arg(0), words(1), false);
                self.does(Role::Writes, arg(0), false);
            }
            // f.write('x'), open('a.ts', 'w').write('x'): the file was told when it
            // was opened.
            "write" | "writelines" | "puts" | "end" => {
                let to = if name.starts_with('.') { self.opened_before(i) } else { self.docs.iter().rev().find(|(n, ..)| *n == of).map(|(_, p, adds)| (p.clone(), *adds)) };
                if let Some((p, adds)) = to {
                    self.fill(Some(Val::Text(p)), words(0), adds);
                }
            }
            // json.dump(data, f), print('x', file=f), fs.writeSync(fd, 'x')
            "dump" | "print" | "writeSync" | "fwrite" | "fputs" if !matches!(last, "torch" | "joblib") => {
                let (to, what) = match f {
                    "dump" => (words(1), words(0)),
                    "print" => (args.iter().find(|(n, _)| *n == Some("file")).map(|(_, t)| *t), words(0)),
                    _ => (words(0), words(1)),
                };
                if let Some((p, adds)) = self.opened_as(to) {
                    self.fill(Some(Val::Text(p)), what, adds);
                }
            }
            "truncate" | "truncateSync" if fs(self) => self.does(Role::Writes, arg(0), false),
            "to_csv" | "to_excel" | "to_json" | "to_parquet" | "to_html" | "to_pickle" | "to_feather" | "to_markdown" | "to_latex" | "to_hdf" | "to_xml" | "to_stata" | "write_csv" | "write_excel" | "write_parquet" => {
                // Without a path they give back a text.
                let p = arg(0).or_else(|| keyed(self, &["path_or_buf", "excel_writer", "path", "buf"]));
                if p.is_some() {
                    self.does(Role::Writes, p.filter(|p| *p != Val::Unknown), false);
                }
            }
            // wb.Save(), excel.ActiveWorkbook.Close(True): under the name it has.
            "save" | "Save" | "saveIncr" | "Close" if if f == "Close" { args.iter().any(|(n, t)| n.is_none_or(|n| n == "SaveChanges") && matches!(t, [Tok::Name(v)] if v.eq_ignore_ascii_case("true"))) } else { args.is_empty() } => {
                let active = last.starts_with("Active");
                if let Some((_, p, _)) = self.docs.iter().rev().find(|(n, ..)| *n == of || active).cloned() {
                    self.does(Role::Writes, Some(Val::Text(p)), false);
                }
            }
            // for line in fileinput.input('so.csv', inplace=True)
            "input" | "FileInput" if keyed(self, &["inplace"]).is_some() => self.does(Role::Writes, arg(0).or_else(|| keyed(self, &["files"])), false),
            // torch.save(model, 'm.pt'), joblib.dump(model, 'm.pkl')
            "save" | "dump" if matches!(last, "torch" | "joblib") => self.does(Role::Writes, arg(1), false),
            "ExportAsFixedFormat" => self.does(Role::Writes, arg(1).or_else(|| keyed(self, &["Filename"])), false),
            "save" | "savefig" | "SaveAs" | "SaveAs2" | "SaveCopyAs" | "save_as" | "saveAs" | "savetxt" | "savez" | "savez_compressed" | "imwrite" | "imsave" | "write_image" | "write_html" | "save_all" | "toFile" => {
                let p = arg(0).or_else(|| keyed(self, &["fname", "fp", "filename", "path", "file", "outfile"]));
                if matches!(p, Some(Val::Text(_) | Val::List(_))) {
                    self.does(Role::Writes, p, false);
                } else if p.is_some() {
                    self.done.unseen = true;
                }
            }
            "ExcelWriter" => self.does(Role::Writes, arg(0), false),
            "Workbook" if last == "xlsxwriter" => self.does(Role::Writes, arg(0), false),
            "extractall" | "extract" | "unpack_archive" if self.lang == Lang::Python && (f == "unpack_archive" || name.contains('.') && !args.is_empty() && last != "str" && self.packs()) || f == "extractall" && args.is_empty() && self.packs() => {
                let to = if f == "extractall" { arg(0).or_else(|| keyed(self, &["path"])) } else { arg(1).or_else(|| keyed(self, &["path", "extract_dir"])) };
                self.does(Role::Unpacks, to.or(Some(Val::Text(".".into()))), false);
            }
            "urlretrieve" => self.does(Role::Writes, arg(1), false),
            "connect" if last == "sqlite3" => {
                let role = if self.only_selects() { Role::Reads } else { Role::Maybe };
                self.does(role, arg(0), false);
            }
            "read_text" | "read_bytes" => self.does(Role::Reads, on, false),
            "readFileSync" | "readFile" | "createReadStream" | "read_csv" | "read_excel" | "read_json" | "read_parquet" | "load_workbook" | "readTextFile" | "readTextFileSync" | "file_get_contents" | "ReadFile" | "readlines" | "loadtxt" | "genfromtxt" | "imread" => self.does(Role::Reads, arg(0), false),
            "read" if matches!(last, "File" | "IO") => self.does(Role::Reads, arg(0), false),
            // docx.Document('a.docx'), PdfReader('a.pdf'), word.Documents.Open('a.docx')
            "Document" | "Presentation" | "PdfReader" | "ExcelFile" | "open_workbook" | "Book" | "Open" => self.does(Role::Reads, arg(0), false),
            _ => {}
        }
    }

    fn moved(&mut self, from: Option<Val>, to: Option<Val>) {
        self.does(Role::Moves, from, true);
        let at = self.done.files.len();
        self.does(Role::Writes, to, false);
        self.done.files[at..].iter_mut().for_each(|e| (e.moved_here, e.over) = (true, true));
    }

    fn copied(&mut self, from: Option<Val>, to: Option<Val>) {
        let name = from.as_ref().and_then(Val::text).map(|t| t.rsplit(['/', '\\']).next().unwrap_or(t).to_string());
        self.does(Role::Reads, from, false);
        // Into a folder: under its own name.
        let to = match (to, name) {
            (Some(Val::Text(t)), Some(n)) if t.ends_with(['/', '\\']) || file(&t, Dialect::PowerShell, self.here).is_some_and(|(p, _)| p.is_dir()) => Some(Val::Text(join(&t, &n))),
            (to, _) => to,
        };
        self.does(Role::Writes, to, false);
    }

    /// open(my $f, '>', 'x'), open(F, '>x')
    fn perl_open(&mut self, vals: &[Val]) {
        let texts: Vec<String> = vals.iter().filter_map(|v| v.text().map(str::to_string)).collect();
        let Some(k) = texts.iter().position(|t| t.trim_start().starts_with(['>', '<', '+'])) else { return };
        let mode = texts[k].trim_start();
        let path = mode.trim_start_matches(['>', '<', '+', ' ']).split(':').next().unwrap_or("").to_string();
        let path = if path.is_empty() || mode.contains(":") && texts.len() > k + 1 { texts.get(k + 1).cloned().unwrap_or_default() } else { path };
        self.path(if mode.contains('>') || mode.contains('+') { Role::Writes } else { Role::Reads }, &path, false);
    }
}

/// `{}`, `{0}`, `{name}` of a format string: not known.
fn holes(t: &str) -> String {
    let mut out = String::new();
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let Some(e) = rest[i..].find('}') else { break };
        out.push(HOLE);
        rest = &rest[i + e + 1..];
    }
    out + rest
}

/// One of what a loop goes through: any of them.
fn one_of(v: Val) -> Val {
    match v {
        Val::List(l) => match &l[..] {
            [] => Val::Unknown,
            [one] => one.clone(),
            _ => Val::List(l),
        },
        _ => Val::Unknown,
    }
}

/// `v` with what `.parent.name` picks out of it.
fn picked(v: Val, names: &str) -> Val {
    names.split('.').filter(|n| !n.is_empty()).fold(v, |v, n| property(&v, n))
}

fn property(v: &Val, name: &str) -> Val {
    let each = |f: &dyn Fn(&str) -> String| match v {
        Val::Text(t) => Val::Text(f(t)),
        Val::List(l) => Val::List(l.iter().map(|x| x.text().map_or(Val::Unknown, |t| Val::Text(f(t)))).collect()),
        Val::Unknown => Val::Unknown,
    };
    match name {
        "parent" => each(&|t| parent(t)),
        // Path(__file__).resolve().parents[1]
        "parents" => v.text().map_or(Val::Unknown, |t| Val::List(std::iter::successors(Some(parent(t)), |p| Some(parent(p))).take(8).map(Val::Text).collect())),
        "path" | "fullpath" => v.clone(),
        // (`f.name` of a temporary file is all of its path.)
        "name" => each(&|t| if t.ends_with(PASSING) { t.to_string() } else { t.rsplit(['/', '\\']).next().unwrap_or(t).to_string() }),
        "stem" => each(&|t| {
            let n = t.rsplit(['/', '\\']).next().unwrap_or(t);
            n.rsplit_once('.').map_or(n, |(s, _)| s).to_string()
        }),
        _ => Val::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn starts(lang: Lang, code: &str) -> Vec<String> {
        read(code, lang, None, None).starts.into_iter().map(|s| s.text).collect()
    }

    fn files(lang: Lang, code: &str) -> Vec<String> {
        let here = Path::new(r"C:\p");
        read(code, lang, Some(here), Some(Path::new(r"C:\p\tools\run.py"))).files.into_iter().filter(|e| e.role != Role::Reads).map(|e| format!("{:?} {}", e.role, e.path.strip_prefix(here).unwrap_or(&e.path).display()).replace('\\', "/")).collect()
    }

    #[test]
    fn commands_a_program_starts() {
        use Lang::*;
        for (lang, code) in [
            (Python, "import subprocess\nsubprocess.run(['git','push'])"), (Python, "import os; os.system('git push')"), (Python, "from subprocess import run, PIPE\nrun('git push', shell=True)"), (Python, "import subprocess as sp\nsp.check_call([\"git\", \"push\"], cwd='.')"),
            (Python, "import subprocess, shlex\nsubprocess.run(shlex.split('git push'))"), (Python, "cmd = ['git', 'push']\nsubprocess.Popen(cmd)"), (Python, "c = 'git ' + 'push'\nos.popen(c)"), (Python, "os.system(' '.join(['git', 'push']))"), (Python, "subprocess.run(\n    ['git',\n     'push'],  # now\n)"),
            (Js, "import {\n  exec,\n  spawn,\n} from 'node:child_process';\nexec('git push');"), (Js, "const {\n  exec: run,\n} = require('child_process'), a = 1;\nconst exec = require('util').promisify(require('child_process').exec);\nexec('git push')"), (Js, "var a=1,{exec:b}=require(\"child_process\"),c=2;b.exec(\"git push\")"),
            (Python, "asyncio.create_subprocess_exec('git', 'push')"), (Js, "require('child_process').execSync('git push')"), (Js, "const { execSync } = require('node:child_process');\nexecSync(`git push`)"), (Js, "import { spawnSync } from 'child_process'\nspawnSync('git', ['push'], { stdio: 'inherit' })"),
            (Js, "import cp from 'child_process'; cp.exec('git push', () => {})"), (Js, "await $`git push`"), (Js, "Bun.spawn(['git', 'push'])"), (Js, "new Deno.Command('git', { args: ['push'] })"), (Ruby, "system 'git push'"), (Ruby, "system('git', 'push')"), (Ruby, "`git push`"),
            (Perl, "system(\"git push\");"), (Php, "<?php shell_exec('git push');"), (Other, "exec.Command(\"git\", \"push\").Run()"), (Other, "os.execute(\"git push\")"),
        ] {
            assert_eq!(starts(lang, code), ["git push"], "{code}");
        }
        for (lang, code) in [
            (Python, "# os.system('git push')\nprint('git push')"), (Python, "'''\nos.system('git push')\n'''"), (Python, "run(x)\napp.run('git push')"), (Js, "const m = /git push/.exec(line); re.exec('git push')"), (Js, "// execSync('git push')\nconsole.log('git push')"), (Python, "logging.info(\"run git push\")"),
        ] {
            assert!(starts(lang, code).is_empty(), "{code}: {:?}", starts(lang, code));
        }
        // What is not known stays a gap, never "anything".
        assert_eq!(starts(Python, "subprocess.run(['git', *args])\nsubprocess.run(f'git {x} --all', shell=True)"), ["git …", "git … --all"]);
        assert_eq!(starts(Python, "subprocess.run(['git','commit','-m','a \"b\"'])"), ["git commit -m 'a \"b\"'"]);
        assert_eq!(read("subprocess.run(['npm','i'], cwd='web')", Python, None, None).starts[0].dir.as_deref(), Some("web"));
    }

    #[test]
    fn files_a_program_changes() {
        use Lang::*;
        for (lang, code, want) in [
            (Python, "open('a.csv','w').write('x')", "Writes a.csv"), (Python, "with open(\"a.csv\", mode='a', encoding='utf-8') as f:\n    f.write('x')", "Writes a.csv"), (Python, "P = 'KeToan/so.csv'\nopen(P, 'r+')", "Writes KeToan/so.csv"),
            (Python, "import openpyxl\nwb = openpyxl.load_workbook('gia.xlsx')\nwb.active['B1'] = 999\nwb.save('gia.xlsx')", "Writes gia.xlsx"), (Python, "D = 'KeToan'\ndf.to_csv(os.path.join(D, 'so.csv'), index=False)", "Writes KeToan/so.csv"), (Python, "Path('KeToan/so.csv').write_text('x')", "Writes KeToan/so.csv"),
            (Python, "base = Path('KeToan')\n(base / 'so.csv').write_text('x')", "Writes KeToan/so.csv"), (Python, "p = Path('a') / 'b.txt'\np.unlink(missing_ok=True)", "Deletes a/b.txt"), (Python, "for p in glob.glob('KeToan/*.csv'):\n    os.remove(p)", "Deletes KeToan/*.csv"),
            (Python, "for f in os.listdir('data'):\n    os.remove(os.path.join('data', f))", "Deletes data/*"), (Python, "for root, dirs, files in os.walk('data'):\n    for f in files:\n        os.remove(os.path.join(root, f))", "Deletes data/**/*"), (Python, "for p in Path('data').rglob('*.txt'):\n    p.unlink()", "Deletes data/**/*.txt"),
            (Python, "shutil.rmtree('data')", "Deletes data"), (Python, "shutil.move('data', 'x')", "Moves data"), (Python, "n = input()\nopen(f'KeToan/{n}.csv', 'w')", "Writes KeToan/*"), (Python, "open(Path(__file__).parent / 'out.txt', 'w')", "Writes tools/out.txt"), (Python, "open('KeToan/%s.csv' % n, 'w')", "Writes KeToan/*"),
            (Python, "import win32com.client as w\nx = w.Dispatch('Excel.Application')\nwb = x.Workbooks.Open(r'C:\\p\\gia.xlsx')\nwb.Sheets(1).Range('A1').Value = 5\nwb.Save()\nwb.Close()", "Writes gia.xlsx"), (Python, "import xlwings as xw\nwb = xw.Book('gia.xlsx')\nwb.save()", "Writes gia.xlsx"), (Python, "with app.books.open('gia.xlsx') as wb:\n    wb.save()", "Writes gia.xlsx"),
            (Python, "wb = x.Workbooks.Open('gia.xlsx')\nx.ActiveWorkbook.Close(True)", "Writes gia.xlsx"), (Python, "for l in fileinput.input('a.csv', inplace=True):\n    print(l)", "Writes a.csv"),
            (Js, "require('fs').writeFileSync('a.csv', 'x')", "Writes a.csv"), (Js, "const fs = require('fs'); const p = 'KeToan/' + 'so.csv'; fs.appendFileSync(p, 'x')", "Writes KeToan/so.csv"), (Js, "require('fs').rmSync('data',{recursive:true})", "Deletes data"), (Js, "import { rm } from 'node:fs/promises'\nawait rm('data', { recursive: true })", "Deletes data"),
            (Js, "import path from 'path'\nfs.unlinkSync(path.join('data', 'a.txt'))", "Deletes data/a.txt"), (Js, "const fs = require('fs');\nfs.open('a.csv', 'w', (e, f) => {})", "Writes a.csv"), (Js, "fs.truncateSync('a.csv')", "Writes a.csv"), (Python, "import zipfile\nzipfile.ZipFile('a.zip').extractall('KeToan')", "Unpacks KeToan"), (Python, "with tarfile.open('a.tar') as t:\n    t.extract('so.csv', 'KeToan')", "Unpacks KeToan"),
            (Js, "XLSX.writeFile(wb, 'gia.xlsx')", "Writes gia.xlsx"), (Js, "await wb.xlsx.writeFile('gia.xlsx')", "Writes gia.xlsx"), (Js, "const X = require('xlsx'); const w = X.readFile('a.xlsx'); X.writeFile(w, 'gia.xlsx')", "Writes gia.xlsx"),
            (Python, "ROOT = Path(__file__).resolve().parent.parent\ndf.to_excel(ROOT / 'KeToan' / 'so.xlsx')", "Writes KeToan/so.xlsx"), (Python, "R = pathlib.Path(__file__).resolve().parents[1]\n(R / 'a.csv').write_text('x')", "Writes a.csv"), (Python, "p = Path('KeToan/2026/so.csv')\np.parent.parent.joinpath('x.csv').unlink()", "Deletes KeToan/x.csv"),
            (Python, "B = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))\nopen(os.path.join(B, 'a.csv'), 'w')", "Writes a.csv"), (Js, "const p = path.resolve(process.cwd(), 'data', '..', 'a.csv'); fs.writeFileSync(p, '')", "Writes a.csv"), (Js, "for (const f of fs.readdirSync('data')) fs.unlinkSync(`data/${f}`)", "Deletes data/*"),
            (Ruby, "File.write('a.csv', 'x')", "Writes a.csv"), (Ruby, "FileUtils.rm_rf 'data'", "Deletes data"), (Perl, "open(my $f, '>', 'a.csv'); print $f 'x';", "Writes a.csv"), (Perl, "unlink 'a.csv';", "Deletes a.csv"), (Php, "<?php file_put_contents('a.csv', 'x');", "Writes a.csv"), (Other, "os.WriteFile(\"a.csv\", b, 0644)", "Writes a.csv"),
        ] {
            assert!(files(lang, code).iter().any(|f| f == want), "{code}: {:?}", files(lang, code));
        }
        for (lang, code) in [
            (Python, "print(open('gia.xlsx').read())"), (Python, "wb = load_workbook('gia.xlsx')\nfor r in wb.active: print(r)"), (Python, "items.remove('gia.xlsx')\ns.replace('a', 'b')\nx = 'a.csv'.replace('a','b')"), (Python, "# open('a.csv','w')\n\"\"\" wb.save('gia.xlsx') \"\"\""), (Js, "fs.readFileSync('a.csv')"), (Js, "map.delete('a.csv'); set.remove('b')"),
            (Python, "with open('a.json') as f:\n    f.truncate(0)"), (Python, "df['n'] = df['x'].str.extract(r'(\\d+)')\ndf['x'].str.extractall('a')"), (Python, "def extract(row):\n    return row\nextract(1)"), (Python, "import zipfile\nfor s in soup('script'):\n    s.extract()"), (Js, "xhr.open('GET', '/api/data'); window.open('a.html', '_blank')"), (Js, "const a = f(x), fs = require('fs'); a.remove('b')"),
            (Python, "form.save()"), (Python, "df.to_csv()"), (Js, "ctx.save(); el.remove()"), (Python, "wb = x.Workbooks.Open('gia.xlsx')\nprint(wb.Sheets(1).Name)\nwb.Close()\nform.save()"), (Python, "wb = x.Workbooks.Open('gia.xlsx', ReadOnly=True)\nwb.Close(False)"), (Python, "wb = x.Workbooks.Open('gia.xlsx')\nwb.Close(SaveChanges=False)"), (Python, "for l in fileinput.input('a.csv'): print(l)"),
        ] {
            assert!(files(lang, code).is_empty(), "{code}: {:?}", files(lang, code));
        }
        assert!(read("open(sys.argv[1], 'w')", Python, None, None).unseen && !read("open('a')", Python, None, None).unseen);
        // What stands behind its name on the line.
        let with = |lang, code: &str| read_with(code, lang, Some(Path::new(r"C:\p")), Some(Path::new(r"C:\p\x.py")), &["uploads".to_string(), "b.txt".to_string()]).files.iter().map(|e| format!("{:?} {}", e.role, e.path.display().to_string().replace(r"C:\p\", ""))).collect::<Vec<_>>();
        assert_eq!(with(Python, "import shutil, sys\nshutil.rmtree(sys.argv[1])"), ["Deletes uploads"]);
        assert_eq!(with(Js, "const fs = require('fs')\nconst dir = process.argv[2]\nfs.rmSync(dir, { recursive: true })"), ["Deletes uploads"]);
        assert_eq!(with(Js, "const args = process.argv.slice(2)\nrequire('fs').unlinkSync(args[1])"), ["Deletes b.txt"]);
        assert!(with(Python, "import os, sys\nfor p in sys.argv[1:]:\n    os.remove(p)").contains(&"Deletes b.txt".to_string()));
    }

    /// `file: text`, `+` for what goes behind it; of what is not all known
    /// `file: old -> new`.
    fn puts(lang: Lang, code: &str) -> Vec<String> {
        let here = Path::new(r"C:\p");
        read(code, lang, Some(here), None).puts.into_iter().map(|f| {
            let name = f.path.strip_prefix(here).unwrap_or(&f.path).display().to_string().replace('\\', "/");
            let what = f.text.unwrap_or_else(|| f.pairs.iter().map(|(old, new)| format!("{old} -> {new}")).collect::<Vec<_>>().join("|"));
            format!("{name}:{} {what}", if f.adds { "+" } else { "" })
        }).collect()
    }

    #[test]
    fn what_a_program_puts_into_a_file() {
        use Lang::*;
        for (lang, code, want) in [
            // All of it is known.
            (Python, "from pathlib import Path\nPath('a.ts').write_text('x: any')", "a.ts: x: any"), (Python, "open('a.ts', 'w').write(\"x: any\")", "a.ts: x: any"), (Python, "Path('a.ts').open('w').write('x')", "a.ts: x"), (Python, "with open('a.ts', 'w', encoding='utf-8') as f:\n    f.write('''let x: any;\n''')", "a.ts: let x: any;\n"), (Python, "f = open('a.ts', 'a')\nf.write('x')\nf.close()", "a.ts:+ x"),
            (Python, "K = 'abc'\nP = 'src/a.ts'\ns = f\"const K = '{K}'\"\ns += ';'\nopen(P, 'w').write(s)", "src/a.ts: const K = 'abc';"), (Python, "open('a.ts', 'w').write('\\n'.join(['a', 'b']))", "a.ts: a\nb"), (Python, "with open('a.ts', 'w') as f:\n    print('x: any', file=f)", "a.ts: x: any"), (Python, "for p in Path('src').glob('*.ts'):\n    p.write_text('x')", "src/*.ts: x"), (Python, "n = input()\nopen(f'src/{n}.ts', 'w').write('x')", "src/*.ts: x"),
            (Js, "require('fs').writeFileSync('a.ts', 'let x: any = 1;')", "a.ts: let x: any = 1;"), (Js, "import { writeFileSync as w } from 'fs'; const fs = require('fs'); fs.appendFileSync('a.ts', `// TODO`)", "a.ts:+ // TODO"), (Js, "const w = fs.createWriteStream('a.ts'); w.write('x: any'); w.end()", "a.ts: x: any"), (Js, "await Bun.write('a.ts', 'x')", "a.ts: x"), (Ruby, "File.write('a.ts', 'x')", "a.ts: x"), (Php, "<?php file_put_contents('a.ts', 'x');", "a.ts: x"),
            // (A `…` that stands in the text is no part nobody knows.)
            (Python, "open('a.ts', 'w').write('''const t = 'Đang tải…';\n''')", "a.ts: const t = 'Đang tải…';\n"), (Js, "const n = 'Lan'; fs.writeFileSync('a.ts', `Chờ ${n}…`)", "a.ts: Chờ Lan…"), (Python, "n = input()\nopen('a.ts', 'w').write(f'{n}: chờ…')", "a.ts:  -> …: chờ…"),
            // Some of it: what takes the place of what.
            (Python, "p = Path('a.ts')\ns = p.read_text()\ns = s.replace('x: number', 'x: any')\np.write_text(s)", "a.ts: x: number -> x: any"), (Python, "p = 'a.ts'\nopen(p, 'w').write(open(p).read().replace('a', 'b') + 'c')", "a.ts: a -> b| -> c"), (Python, "import re\ns = open('a.ts').read()\ns = re.sub(r'x: \\w+', 'x: any', s)\nopen('a.ts', 'w').write(s)", "a.ts: x: \\w+ -> x: any"), (Python, "p = 'a.ts'\ns = open(p).read()\ni = s.index('x')\ns = s[:i] + 'b: any\\n' + s[i:]\nopen(p, 'w').write(s)", "a.ts:  -> b: any\n"),
            (Python, "s = open('a.ts').read()\nfor old, new in [('a', 'b'), ('c', 'd')]:\n    s = s.replace(old, new)\nopen('a.ts', 'w').write(s)", "a.ts: a -> b|c -> d"), (Python, "o = []\nfor k in [1]:\n    o.append('x: any')\nopen('a.ts', 'w').write('\\n'.join(o))", "a.ts: x: any"), (Python, "o = 'a: x\\nb'.split('\\n')\no.insert(1, 'c')\no[0] = 'd: x'\nopen('a.ts', 'w').write('\\n'.join(o))", "a.ts: d: x\nc\nb"), (Python, "R = {'a': 'b'}\ns = open('a.ts').read()\nfor k, v in R.items():\n    s = s.replace(k, v)\nopen('a.ts', 'w').write(s)", "a.ts:  -> b"), (Python, "l = open('a.ts').read().split('\\n')\nl.insert(3, '// TODO')\nl[0] = 'x'\nopen('a.ts', 'w').write('\\n'.join(l))", "a.ts:  -> \n| -> // TODO| -> x"),
            (Js, "let s = fs.readFileSync('a.ts', 'utf8'); s = s.replace(/x: number/g, 'x: any'); fs.writeFileSync('a.ts', s)", "a.ts: x: number -> x: any"), (Python, "import json\nd = {'key': 'abc'}\njson.dump(d, open('a.json', 'w'))", "a.json: key -> | -> abc"),
        ] {
            assert!(puts(lang, code).iter().any(|p| p == want), "{code}\n{:?}", puts(lang, code));
        }
        for (lang, code) in [
            // What is asked for, printed or sent goes into no file.
            (Python, "s = open('a.ts').read()\nif ': any' in s:\n    print('TODO')\nopen('n.md', 'w').write(str(s.count(': any')))"), (Python, "r = requests.get('https://a.vn', headers={'Authorization': 'Bearer abc'})\nopen('a.json', 'w').write(r.text)"), (Python, "print('x: any')\nsys.stdout.write('x: any')"), (Js, "res.write('x'); res.end('y'); console.log('// TODO')"), (Python, "open('a.ts').read()"), (Python, "open(sys.argv[1], 'w').write('x')"),
        ] {
            assert!(puts(lang, code).is_empty(), "{code}\n{:?}", puts(lang, code));
        }
        // A variable that is filled anew has nothing of what it held.
        assert_eq!(puts(Python, "s = open('a.md').read()\ns = s.replace('a', 'TODO')\nopen('a.md', 'w').write(s)\ns = open('b.ts').read()\ns = s.replace('b', 'c')\nopen('b.ts', 'w').write(s)"), ["a.md: a -> TODO", "b.ts: b -> c"]);
        // Calls in calls, a hundred deep.
        let deep = format!("s = {}s{}\nopen('a.ts', 'w').write(s)", "re.sub('a', 'b', ".repeat(100), ")".repeat(100));
        assert_eq!(puts(Python, &deep).len(), 1);
        // Both halves of a list of pairs are known now.
        assert_eq!(files(Python, "for a, b in [('x', 'KeToan/y'), ('z', 'KeToan/t')]:\n    shutil.move(a, b)"), ["Moves x", "Moves z", "Writes KeToan/y", "Writes KeToan/t"]);
        assert_eq!(files(Python, "p = 'KeToan/'\np += 'so.csv'\nopen(p, 'w')"), ["Writes KeToan/so.csv"]);
    }

    /// What libraries open, and what lies in the home folder.
    #[test]
    fn files_a_program_opens() {
        use Lang::*;
        let reads = |lang, code: &str| read(code, lang, Some(Path::new(r"C:\p")), None).files.into_iter().filter(|e| e.role == Role::Reads).map(|e| e.path).collect::<Vec<_>>();
        for (lang, code) in [
            (Python, "import docx\nd = docx.Document('a.x')\nprint(d.paragraphs)"), (Python, "from pptx import Presentation\nprint(Presentation('a.x').slides)"), (Python, "print(PdfReader(r'C:\\p\\a.x').pages[0].extract_text())"), (Python, "x = pd.ExcelFile('a.x')\nprint(x.sheet_names)"), (Python, "xlrd.open_workbook('a.x')"), (Python, "wb = xw.Book('a.x')\nwb.save('b.x')"),
            (Python, "x = w.Dispatch('Word.Application')\nd = x.Documents.Open('a.x')\nprint(d.Range().Text)"), (Other, "f, err := os.Open(\"a.x\")"),
        ] {
            assert_eq!(reads(lang, code), [Path::new(r"C:\p\a.x")], "{code}");
        }
        let home = dirs::home_dir().unwrap().join("Documents").join("a.txt");
        for (lang, code) in [
            (Python, "from pathlib import Path\nprint((Path.home()/'Documents'/'a.txt').read_text())"), (Python, "import pathlib\np = pathlib.Path.home().joinpath('Documents', 'a.txt')\nprint(open(p).read())"), (Js, "const fs=require('fs'),os=require('os'),p=require('path');fs.readFileSync(p.join(os.homedir(),'Documents','a.txt'),'utf8')"), (Js, "import { homedir } from 'os'\nfs.readFileSync(`${homedir()}/Documents/a.txt`)"),
        ] {
            assert_eq!(reads(lang, code), [home.clone()], "{code}");
        }
        for (lang, code) in [(Python, "d = docx.Document()\nd.add_paragraph('x')"), (Js, "const d = new Document({ title: 'a.x' })"), (Python, "print(Path.home())\nprint(house.home())"), (Python, "open(house.home() + '/a.txt')")] {
            assert!(reads(lang, code).is_empty(), "{code}: {:?}", reads(lang, code));
        }
    }

    /// What a bundler makes: one line, no `;` for long. It is asked about at
    /// every start, so it must not hold anything up.
    #[test]
    fn a_bundle_is_read_in_no_time() {
        let one = "n7=function(e,t,n){return t.call(this,e),n.remove(),e.exports=function(r,o){return r.call(o,n),o.exec(r),t.exports[n]=e,r},e.push([t,n,e]),n}";
        let bundle = format!("!function(e,t){{var a=require(\"path\"),{}}}(this,{{}});", vec![one; 1_200].join(","));
        let begun = std::time::Instant::now();
        let done = read(&bundle, Lang::Js, Some(Path::new(r"C:\p")), None);
        assert!(done.files.is_empty() && done.starts.is_empty(), "{:?}", done.files.first());
        assert!(begun.elapsed().as_secs() < 20, "{:?} for {} KB", begun.elapsed(), bundle.len() / 1000);
        // A name of a hundred thousand parts.
        read(&format!("a.b = 1\nx({})", vec!["a"; 100_000].join(".")), Lang::Js, None, None);
    }

    /// One call behind the other, thousands of them, as generated code has it: each
    /// is read once, not once more for every one that follows.
    #[test]
    fn a_long_chain_of_calls_is_read_in_no_time() {
        let chain: String = (0..6_000).map(|i| format!(".m{i}(b.c({i}),'q')")).collect();
        let begun = std::time::Instant::now();
        assert_eq!(files(Lang::Js, &format!("const x = a(1){chain};\nrequire('fs').rmSync('data');")), ["Deletes data"]);
        assert!(begun.elapsed().as_secs() < 20, "{:?}", begun.elapsed());
        // What people write is followed as before.
        assert_eq!(files(Lang::Python, "from pathlib import Path\nPath('a').resolve().absolute().joinpath('b').joinpath('c.txt').unlink()"), ["Deletes a/b/c.txt"]);
    }

    #[test]
    fn any_text_can_be_read() {
        for lang in [Lang::Python, Lang::Js, Lang::Ruby, Lang::Perl, Lang::Php, Lang::Other] {
            for t in ["", "\\", "'", "\"\"\"", "f'{", "${", "`", "((((", "))))", "a.b.c(", "x = ", "for", "for x in", "open(", "[1,", "/", "/a", "%w[", "é = 'ü'\nopen(é,'w')", "a ? b : c", ".x(", "Path().parent.parent(", "\u{1}\u{2}"] {
                read(t, lang, None, None);
            }
        }
    }
}
