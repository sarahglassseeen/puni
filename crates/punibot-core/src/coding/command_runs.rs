//! The commands a command line runs, one [`Run`] each, as the owner's rules
//! judge them: without what stands in front of a command (`X=1`, `if !`,
//! `timeout 5`, `npx`), with those it starts in turn (`cmd /c`, `xargs`, `find
//! -exec`, a heredoc fed to `bash`), and with the values the line gives its own
//! variables.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::command_files::{self, Lists};
use super::command_risk::{behind_assignment, behind_keyword, canonical, folder, inner_command, is_slash, placed_of, prints, Dialect, Segment, Word, STDIN};
use super::launchers::{self, Place};
use crate::tools::shell_pick::{as_run, joined};

/// A program's name as [`Run::program`] spells it.
pub fn program_name(name: &str) -> String {
    canonical(name, Dialect::PowerShell)
}

/// One command a command line runs, as the owner's command rules see it.
#[derive(Debug, Clone, Default)]
pub struct Run {
    /// One spelling for every way of writing the program: no folder, no
    /// `.exe`, aliases spelled out (`del`, `rm`, `ri` → `remove-item`).
    pub program: String,
    /// The program as written.
    pub head: Word,
    /// The program is a variable that is called (`& $tool`, `$cmd push`): it
    /// may be anything. Not a property or a method (`$_.Length`, `$x.Count`).
    pub dynamic: bool,
    /// Started with the call operator `&`, or by another program.
    pub called: bool,
    pub args: Vec<Word>,
    /// Files written by redirection. A redirection without a command
    /// (`> file`) is a run of its own, without a program.
    pub writes: Vec<String>,
    /// The folder it runs in, as far as that can be told.
    pub cwd: Option<PathBuf>,
    pub dialect: Dialect,
    /// Its redirection adds to the file (`>>`).
    pub appends: bool,
    /// Files its input comes from: `< file`.
    pub reads: Vec<String>,
    /// Files printed into its input: `cat file |`.
    pub feeds: Vec<String>,
    /// Text it gets as its input: a heredoc, `<<<`, what `echo` in front of
    /// the pipe prints.
    pub stdin: Option<String>,
    /// Takes its input from the command before it.
    pub piped: bool,
    /// Paths the command in front of the pipe lists: `find data |`.
    pub listed: Vec<String>,
    /// It gets more arguments, which cannot be told here (`xargs`).
    pub more: bool,
    /// `NAME=value` in front of it.
    pub env: Vec<String>,
    /// The run that starts this one, by its place in the list: a launcher, a
    /// shell.
    pub by: Option<usize>,
    /// In a container or on another machine: its paths are not this PC's.
    pub away: bool,
    /// Its words are the arguments of this .NET method: `[IO.File]::Delete`.
    pub method: Option<String>,
}

impl Run {
    /// The program and its arguments.
    pub fn words(&self) -> Vec<&str> {
        std::iter::once(&self.head).chain(&self.args).map(|w| w.text.as_str()).collect()
    }
}

/// Every command `cmd` runs, inner ones included (`cmd /c`, `powershell -c`
/// and `-EncodedCommand`, `bash -c`, `iex "…"`, `Start-Process x
/// -ArgumentList …`, behind `$x =`), each with the folder it runs in. What
/// starts another command stands in front of it.
pub fn runs(cmd: &str, dialect: Dialect, cwd: Option<&Path>) -> Vec<Run> {
    let mut r = Reading { out: Vec::new(), alias: HashMap::new() };
    let text = as_run(cmd, dialect);
    let from = From { dialect, cwd, level: 0, by: None, away: false, stdin: None };
    // PUNI runs the script itself, but a rule about `powershell` still counts.
    if let Some(w) = crate::tools::shell_pick::unwrapped(cmd).filter(|_| dialect == Dialect::PowerShell) {
        let args = w.options.iter().map(|o| Word::new(o)).chain([Word::new("-Command"), Word { quoted: true, ..Word::new(&w.script) }]).collect();
        r.out.push(Run { program: w.program.clone(), head: Word::new(&w.program), args, cwd: cwd.map(Path::to_path_buf), dialect, ..Default::default() });
        r.line(&text, From { by: Some(0), level: 1, ..from });
    } else {
        r.line(&text, from);
    }
    // Typed into a running shell it stays as it is: `s\rc` is `src` there.
    if dialect == Dialect::Posix && text != joined(cmd) {
        r.line(cmd, from);
    }
    // `$env:HUSKY = 0; git commit`, `export SKIP=eslint; …`: it holds for all of them.
    static SET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)(?:\$env:|\bexport\s+|\bset\s+"?)([a-z_]\w*)\s*=\s*["']?([^"';&|\s]*)"#).unwrap());
    if cmd.contains('=') {
        let set: Vec<String> = SET.captures_iter(cmd).take(20).map(|c| format!("{}={}", &c[1], &c[2])).collect();
        r.out.iter_mut().filter(|_| !set.is_empty()).for_each(|run| run.env.extend(set.iter().cloned()));
    }
    r.out
}

/// Where a command line stands that is being read.
#[derive(Clone, Copy)]
struct From<'a> {
    dialect: Dialect,
    cwd: Option<&'a Path>,
    level: usize,
    by: Option<usize>,
    away: bool,
    /// What the line as a whole gets as its input: `ssh host 'bash -s' <<EOF`.
    stdin: Option<&'a str>,
}

struct Reading {
    out: Vec<Run>,
    /// Names the line gives a command: `Set-Alias g git`, `alias gp='git push'`.
    alias: HashMap<String, String>,
}

/// More commands than this in one line (or script) are not read.
const MOST: usize = 3_000;
/// So many programs that start each other are followed (`sudo env bash -c x`).
const DEEPEST: usize = 40;

impl Reading {
    fn line(&mut self, cmd: &str, from: From) {
        if cmd.trim().is_empty() || self.out.len() > MOST {
            return;
        }
        if from.level > DEEPEST {
            // Not read any further: it may be anything.
            return self.out.push(Run { dynamic: true, by: from.by, away: from.away, dialect: from.dialect, ..Default::default() });
        }
        let cmd = if from.dialect == Dialect::Cmd { with_marks(cmd) } else { Cow::Borrowed(cmd) };
        let segs = placed_of(&cmd, from.dialect, from.cwd).0;
        // The run each segment ends with: what it prints goes into the pipe.
        let mut ends: Vec<Option<usize>> = Vec::with_capacity(segs.len());
        for (i, (seg, here)) in segs.iter().enumerate() {
            let before = (0..i).rev().find(|k| segs[*k].0.within == seg.within).filter(|_| seg.piped).and_then(|k| ends[k]);
            let mut first = Run {
                called: seg.called,
                writes: seg.writes.clone(),
                appends: seg.appends,
                reads: seg.reads.clone(),
                stdin: seg.stdin.clone().or_else(|| from.stdin.filter(|_| !seg.piped).map(str::to_string)),
                piped: seg.piped,
                cwd: here.clone(),
                dialect: from.dialect,
                by: from.by,
                away: from.away,
                method: method_of(&segs, seg).filter(|_| from.dialect == Dialect::PowerShell),
                ..Default::default()
            };
            if let Some(b) = before.map(|b| &self.out[b]) {
                let words: Vec<Word> = std::iter::once(&b.head).chain(&b.args).cloned().collect();
                first.stdin = first.stdin.take().or_else(|| prints(&words, b.stdin.as_deref(), b.dialect == Dialect::Posix));
                match command_files::lists(&words, b.dialect) {
                    Lists::Paths(p) => first.listed = p,
                    // `find … | sort | xargs rm`
                    Lists::Passes => (first.listed, first.feeds) = (b.listed.clone(), b.feeds.clone()),
                    Lists::Shows(files) => first.feeds = files,
                    Lists::Nothing => {}
                }
            }
            let at = self.out.len();
            for (env, words) in commands_in(&seg.words, from.dialect) {
                self.command(words, Run { env, ..first.clone() }, seg.inner, from);
            }
            if self.out.len() == at && !(seg.writes.is_empty() && seg.reads.is_empty()) {
                self.out.push(first);
            }
            ends.push((self.out.len() > at).then(|| self.out.len() - 1));
        }
    }

    /// One command and what it starts. `run`: what is known of it already.
    fn command(&mut self, words: &[Word], mut run: Run, inner: bool, from: From) {
        let dialect = from.dialect;
        let posix = dialect == Dialect::Posix;
        let mut words: Vec<Word> = words.iter().flat_map(|w| settled(w, posix)).collect();
        if let Some(real) = words.first().filter(|w| !w.quoted).and_then(|w| self.alias.get(&w.text.to_lowercase())) {
            let real: Vec<Word> = if posix { real.split_whitespace().map(Word::new).collect() } else { vec![Word::new(real)] };
            words.splice(..1, real);
        }
        let Some((head, args)) = words.split_first() else { return };
        if self.out.len() > MOST {
            return;
        }
        run.program = canonical(&head.text, Dialect::PowerShell);
        let printed = posix && head.text.is_empty() && !head.fills.is_empty();
        // Behind that many of them it may be anything.
        let deep = from.level > DEEPEST;
        // (`& $_.FullName` behind `ls *.ps1`: those files, not just anything.)
        let listed = head.text.contains(['*', '?']) && !head.text.contains(['$', '%', '(']);
        run.dynamic = printed || deep || head.dynamic && !listed && (run.called || (posix || !inner) && bare_variable(&head.text));
        run.head = head.clone();
        run.args = args.to_vec();
        let at = self.out.len();
        let here = run.cwd.clone();
        // What it starts gets its input; its redirections are its own.
        let given = Run { called: true, writes: Vec::new(), reads: Vec::new(), appends: false, env: Vec::new(), by: Some(at), args: Vec::new(), ..run.clone() };
        self.out.push(run);
        if deep {
            return;
        }
        let next = From { level: from.level + 1, by: Some(at), cwd: here.as_deref().or(from.cwd), stdin: None, ..from };
        let local = canonical(&head.text, dialect);
        if let Some((text, d)) = inner_command(&local, args) {
            return self.line(&text, From { dialect: d, stdin: given.stdin.as_deref(), ..next });
        }
        if let Some(d) = shell(&local) {
            if reads_input(&local, args) {
                self.line(given.stdin.as_deref().unwrap_or(""), From { dialect: d, ..next });
            }
            return;
        }
        match given.program.as_str() {
            "set-alias" | "new-alias" | "sal" | "nal" if dialect == Dialect::PowerShell => {
                let plain: Vec<&Word> = args.iter().filter(|w| w.quoted || !w.text.starts_with('-')).collect();
                if let [name, value, ..] = plain[..] {
                    self.alias.insert(name.text.to_lowercase(), value.text.clone());
                }
                return;
            }
            "alias" if posix => {
                self.alias.extend(args.iter().filter_map(|w| w.text.split_once('=')).map(|(n, v)| (n.to_lowercase(), v.to_string())));
                return;
            }
            "at" | "batch" => return self.line(given.stdin.as_deref().unwrap_or(""), next),
            "invoke-expression" | "eval" => {
                let text = args.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                let text = if text.trim().is_empty() { given.stdin.clone().unwrap_or_default() } else { text };
                return self.line(&text, next);
            }
            // source <(echo 'git push')
            "source" | "." if args.first().is_some_and(|w| w.text.is_empty() || STDIN.contains(&w.text.as_str())) => return self.line(given.stdin.as_deref().unwrap_or(""), next),
            // Start-Process git -ArgumentList 'push', 'origin'; start "" git push
            "start-process" => {
                let words = if dialect == Dialect::PowerShell { started(args) } else { behind_start(args) };
                return self.command(&words, given.clone(), false, next);
            }
            "find" if posix => {
                let found = match command_files::lists(&words, dialect) {
                    Lists::Paths(p) => p,
                    _ => Vec::new(),
                };
                let mut i = 0;
                while let Some(k) = args.iter().skip(i).position(|w| matches!(w.text.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")) {
                    let start = i + k + 1;
                    let end = args[start..].iter().position(|w| matches!(w.text.as_str(), ";" | "+")).map_or(args.len(), |n| start + n);
                    self.command(&put_in(&args[start..end], "{}", &found), given.clone(), false, next);
                    i = end;
                }
                return;
            }
            "fd" | "fdfind" => {
                if let Some(k) = args.iter().position(|w| matches!(w.text.as_str(), "-x" | "-X" | "--exec" | "--exec-batch")) {
                    let found = match command_files::lists(&words[..=k], dialect) {
                        Lists::Paths(p) => p,
                        _ => Vec::new(),
                    };
                    let mut inner = args[k + 1..].to_vec();
                    if !inner.iter().any(|w| w.text.contains("{}")) {
                        inner.push(Word::new("{}"));
                    }
                    self.command(&put_in(&inner, "{}", &found), given.clone(), false, next);
                }
                return;
            }
            _ => {}
        }
        let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        let Some(s) = launchers::start(&texts) else {
            // ssh host <<'EOF'
            if matches!(local.as_str(), "ssh" | "wsl") {
                self.line(given.stdin.as_deref().unwrap_or(""), From { dialect: Dialect::Posix, away: next.away || local == "ssh", ..next });
            }
            return;
        };
        if s.or_script && words.get(s.at).is_some_and(|w| has_script(next.cwd, &w.text)) {
            return;
        }
        let dir = s.dir.as_deref().and_then(|d| folder(&Word::new(d), next.cwd, dialect));
        let next = From { away: next.away || s.place == Place::Away, cwd: dir.as_deref().or(next.cwd), ..next };
        let mut given = Run { cwd: dir.clone().or(given.cwd.clone()), away: next.away, ..given };
        for t in &s.texts {
            self.line(t, From { dialect: if dialect == Dialect::Posix || s.place != Place::Here { Dialect::Posix } else { dialect }, stdin: given.stdin.as_deref(), ..next });
        }
        if !s.texts.is_empty() {
            return;
        }
        let mut inner = words[s.at..].to_vec();
        if local == "xargs" {
            let options = &texts[..s.at];
            let mark = options.iter().enumerate().find_map(|(i, w)| match *w {
                "-I" | "--replace" => options.get(i + 1).map(|m| m.to_string()),
                "-i" => Some("{}".to_string()),
                w => w.strip_prefix("-I").or_else(|| w.strip_prefix("--replace=")).filter(|m| !m.is_empty()).map(str::to_string),
            });
            let mut listed = std::mem::take(&mut given.listed);
            if listed.is_empty() {
                // `cat list.txt | xargs rm`, `xargs rm < list.txt`, `xargs -a list.txt rm`
                let from = options.windows(2).find(|p| matches!(p[0], "-a" | "--arg-file")).map(|p| p[1].to_string());
                let files = from.iter().chain(&given.feeds).chain(&self.out[at].reads);
                let small = |p: &PathBuf| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() < 64_000);
                let texts = files.filter_map(|f| command_files::file(f, dialect, given.cwd.as_deref())).map(|(p, _)| p).filter(small).filter_map(|p| std::fs::read_to_string(p).ok());
                listed = texts.flat_map(|t| t.split(['\n', '\0']).map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).take(300).collect::<Vec<_>>()).collect();
            }
            match mark {
                Some(m) => inner = put_in(&inner, &m, &listed),
                None => {
                    given.more = listed.is_empty();
                    inner.extend(listed.iter().map(|p| path_word(p)));
                }
            }
        }
        self.command(&inner, given, false, next);
    }
}

/// The method whose arguments stand in `seg`: `[IO.File]::Delete('a')`.
fn method_of(segs: &[(Segment, Option<PathBuf>)], seg: &Segment) -> Option<String> {
    let id = seg.within.last()?.0;
    let outer = segs.iter().map(|(s, _)| s).find(|s| s.method && s.blocks.contains(&id))?;
    outer.words.iter().rev().map(|w| &w.text).find(|t| t.contains(['.', ':'])).cloned()
}

/// A path that was found, as a word: it may hold wildcards.
fn path_word(p: &str) -> Word {
    Word { dynamic: true, ..Word::new(p) }
}

/// `words` with every `mark` replaced by the paths; by a value nobody knows
/// when there are none.
fn put_in(words: &[Word], mark: &str, paths: &[String]) -> Vec<Word> {
    words
        .iter()
        .flat_map(|w| {
            if !w.text.contains(mark) {
                return vec![w.clone()];
            }
            if paths.is_empty() {
                return vec![Word { text: w.text.replace(mark, "$()"), dynamic: true, ..w.clone() }];
            }
            paths.iter().map(|p| Word { text: w.text.replace(mark, p), dynamic: true, ..w.clone() }).collect()
        })
        .collect()
}

/// A line for cmd.exe with quotation marks around the folder that its `cd` takes
/// without any: `cd /d C:\Dự án\web`.
fn with_marks(line: &str) -> Cow<'_, str> {
    static GOES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)((?:^|[&|(\n])\s*@?(?:cd|chdir|pushd)[ \t]+(?:/d[ \t]+)?)([^"&|<>()^\r\n]+)"#).expect("goes"));
    GOES.replace_all(line, |c: &regex::Captures| {
        let (to, end) = c.get(2).map_or(("", 0), |m| (m.as_str(), m.end()));
        // (`cd /d C:\x 2>nul`: that digit belongs to what is redirected.)
        let own = to.strip_suffix(|d: char| d.is_ascii_digit()).filter(|t| t.ends_with([' ', '\t']) && line[end..].starts_with(['<', '>']));
        let dir = own.unwrap_or(to).trim_end();
        if dir.contains(char::is_whitespace) { format!("{}\"{dir}\"{}", &c[1], &to[dir.len()..]) } else { c[0].to_string() }
    })
}

/// The words of the command `Start-Process` starts.
fn started(args: &[Word]) -> Vec<Word> {
    let mut file: Option<Word> = None;
    let mut list: Vec<&Word> = Vec::new();
    let mut i = 0;
    while let Some(w) = args.get(i) {
        i += 1;
        let low = w.text.to_ascii_lowercase();
        // One word, and those behind its commas.
        let taken = |i: &mut usize| {
            let from = *i;
            if args.get(*i).is_some() {
                *i += 1;
                while args.get(*i).is_some_and(|v| v.listed) {
                    *i += 1;
                }
            }
            &args[from..*i]
        };
        if w.quoted || !low.starts_with('-') {
            i -= 1;
            let words = taken(&mut i);
            if file.is_none() { file = words.first().cloned() } else { list.extend(words) }
            continue;
        }
        let name = low.trim_start_matches('-').split(':').next().unwrap_or("").to_string();
        let is = |full: &str, least: usize| name.len() >= least && full.starts_with(&name);
        if is("filepath", 1) || name == "path" {
            file = taken(&mut i).first().cloned();
        } else if is("argumentlist", 1) || name == "args" || name == "arguments" {
            // `-ArgumentList 'push' 'origin'` is written, too.
            while args.get(i).is_some_and(|v| v.quoted || !v.text.starts_with('-') || v.listed) {
                list.extend(taken(&mut i));
            }
        } else if is("workingdirectory", 2) || is("verb", 2) || is("windowstyle", 2) || name.starts_with("redirect") || is("credential", 1) || is("environment", 1) {
            taken(&mut i);
        }
    }
    // A shell gets what it is to run as one text, however that was put into words.
    if let Some(words) = file.as_ref().and_then(|f| told_to_run(&canonical(&f.text, Dialect::PowerShell), &list)) {
        return file.into_iter().chain(words).collect();
    }
    let split = |w: &Word| -> Vec<Word> {
        // `'a.py "C:\Dự án\b.csv"'`: what stands in quotation marks is one word.
        let mut quoted = false;
        let parts = w.text.split(|c: char| {
            quoted ^= c == '"';
            !quoted && matches!(c, ',' | ' ')
        });
        let parts: Vec<&str> = if is_one_path(&w.text) { vec![w.text.as_str()] } else { parts.filter(|t| !t.is_empty()).collect() };
        let bare = |t: &str| if t.contains('"') { t.replace('"', "") } else { t.trim_matches('\'').to_string() };
        parts.into_iter().map(|t| Word { text: bare(t), dynamic: w.dynamic, ..Default::default() }).collect()
    };
    file.into_iter().chain(list.into_iter().flat_map(split)).collect()
}

/// The words of the shell `name` that is started with `list`: its options, and in
/// one piece, with its quotation marks, what it is to run (`-Command cd 'C:\ws';
/// npm run dev`). `None` when it is given a script, or nothing.
fn told_to_run(name: &str, list: &[&Word]) -> Option<Vec<Word>> {
    let posix = shell(name)? == Dialect::Posix;
    // (What an inner command prints and nobody knows stays to be seen.)
    let texts = list.iter().map(|w| {
        let mut t = w.text.clone();
        w.fills.iter().rev().filter(|(at, _)| w.text.is_char_boundary(*at)).for_each(|(at, _)| t.insert_str(*at, "$()"));
        t
    });
    let line = texts.collect::<Vec<_>>().join(" ");
    let mut rest = line.trim();
    let mut words: Vec<Word> = Vec::new();
    // (Its options are few, but a script may be given any number of words.)
    while words.len() < 20 {
        words.push(Word::new(rest));
        let all = inner_command(name, &words).is_some_and(|(text, _)| text == rest);
        // (Without `-Command` it may be a script and what that is given.)
        if all && script_of_shell(name, &words).is_none_or(|w| w.text.contains(';')) {
            words.pop();
            words.push(Word { quoted: true, dynamic: list.iter().any(|w| w.dynamic), ..Word::new(&unmarked(rest, posix)) });
            return Some(words);
        }
        words.pop();
        let mut quoted = false;
        let end = rest.find(|c: char| {
            quoted ^= c == '"';
            c == ' ' && !quoted
        })?;
        words.push(Word::new(rest[..end].trim_matches('"')));
        rest = rest[end..].trim_start();
    }
    None
}

/// What a shell is to run without the quotation marks around all of it or around
/// its first command, which only hold it together on the way there. (A program
/// with blanks in its path keeps its own.)
fn unmarked(text: &str, posix: bool) -> String {
    let mark = if posix && text.starts_with('\'') { '\'' } else { '"' };
    let bare = text.strip_prefix(mark).and_then(|r| {
        let next = r.match_indices(mark).map(|(i, _)| i).find(|i| !r[..*i].ends_with('\\'))?;
        // One behind a blank opens another text: `"cd /d "C:\Dự án\web" && npm run dev"`.
        let end = if next == 0 || r[..next].ends_with([' ', '=', '(']) { r.rfind(mark)? } else { next };
        (!is_one_path(&r[..end])).then(|| format!("{}{}", &r[..end], &r[end + 1..]))
    });
    bare.unwrap_or_else(|| text.to_string()).replace("\\\"", "\"")
}

/// Whether all of an argument is one path with blanks in it (`C:\Dự án\a.html`),
/// not a file and what it is given (`C:\x\a.py b.csv --fast`).
fn is_one_path(arg: &str) -> bool {
    let t = arg.trim_matches(['\'', '"']);
    let drive = t.starts_with(|c: char| c.is_ascii_alphabetic()) && t.get(1..3).is_some_and(|r| matches!(r, ":\\" | ":/"));
    let mut words = t.split(' ');
    let first = words.next().and_then(|w| w.rsplit(['/', '\\']).next()).unwrap_or("");
    drive && !t[3..].contains([':', '"', '\'']) && !first.contains('.') && !words.any(|w| w.len() > 1 && w.starts_with(['-', '/']))
}

/// The words of the command cmd.exe's `start` starts: behind the title and its
/// switches.
fn behind_start(args: &[Word]) -> Vec<Word> {
    let mut i = usize::from(args.len() > 1 && args[0].quoted);
    while let Some(w) = args.get(i) {
        let t = w.text.to_ascii_lowercase();
        let t = t.strip_prefix('/').filter(|r| r.starts_with('/')).unwrap_or(&t);
        if matches!(t, "/d" | "/node" | "/affinity") {
            i += 2;
        } else if !w.quoted && (is_slash(t) || matches!(t, "/wait" | "/min" | "/max" | "/low" | "/normal" | "/high" | "/realtime" | "/abovenormal" | "/belownormal" | "/separate" | "/shared")) {
            i += 1;
        } else {
            break;
        }
    }
    args.get(i..).unwrap_or(&[]).to_vec()
}

/// The dialect of a shell.
pub(super) fn shell(name: &str) -> Option<Dialect> {
    match name {
        "powershell" | "pwsh" => Some(Dialect::PowerShell),
        "cmd" => Some(Dialect::Cmd),
        "bash" | "sh" | "zsh" | "dash" | "ash" | "ksh" => Some(Dialect::Posix),
        _ => None,
    }
}

/// The file a shell is given to run (`bash -x a.sh`, `powershell -File a.ps1`).
pub fn script_of_shell<'a>(name: &str, args: &'a [Word]) -> Option<&'a Word> {
    let mut i = 0;
    while let Some(w) = args.get(i) {
        let t = w.text.to_ascii_lowercase();
        match name {
            _ if t == "-" => return None,
            // bash <(echo x): what it prints is read.
            _ if t.is_empty() && w.dynamic => i += 1,
            "powershell" | "pwsh" => {
                let name = t.trim_start_matches('-').split(':').next().unwrap_or("").to_string();
                if w.quoted || !t.starts_with('-') {
                    return Some(w);
                }
                if "file".starts_with(&name) {
                    return args.get(i + 1);
                }
                if "command".starts_with(&name) || name == "ec" || "encodedcommand".starts_with(&name) {
                    return None;
                }
                i += if powershell_takes_value(&name) { 2 } else { 1 };
            }
            "cmd" => {
                if matches!(t.as_str(), "/c" | "/k" | "/r" | "//c" | "//k") {
                    return None;
                }
                if w.quoted || !t.starts_with('/') {
                    return Some(w);
                }
                i += 1;
            }
            _ => {
                if w.quoted || !t.starts_with(['-', '+']) {
                    return Some(w);
                }
                // `-c` is a command, `-s` the input; what follows are their values.
                if !t.starts_with("--") && t.contains(['c', 's']) {
                    return None;
                }
                i += if matches!(t.as_str(), "--rcfile" | "--init-file") || !t.starts_with("--") && t.ends_with('o') { 2 } else { 1 };
            }
        }
    }
    None
}

/// Whether an option of powershell.exe is followed by its value.
pub(super) fn powershell_takes_value(name: &str) -> bool {
    let is = |full: &str, least: usize| name.len() >= least && full.starts_with(name);
    matches!(name, "ep" | "wd" | "if" | "of") || is("executionpolicy", 2) || is("version", 1) || is("windowstyle", 1) || is("workingdirectory", 2) || is("outputformat", 1) || is("inputformat", 2) || is("configurationname", 3) || is("configurationfile", 3) || is("custompipename", 2) || is("settingsfile", 2) || is("psconsolefile", 1)
}

/// Whether a shell runs what it reads from its input.
fn reads_input(name: &str, args: &[Word]) -> bool {
    script_of_shell(name, args).is_none_or(|w| STDIN.contains(&w.text.as_str()))
}

/// A script of that name in the package.json at or above `dir`.
fn has_script(dir: Option<&Path>, name: &str) -> bool {
    let Some(v) = dir.and_then(package_json) else { return false };
    v["scripts"].get(name).is_some()
}

/// The package.json a package manager started in `dir` reads.
pub fn package_json(dir: &Path) -> Option<serde_json::Value> {
    let text = dir.ancestors().take(6).find_map(|d| std::fs::read_to_string(d.join("package.json")).ok())?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// The commands in the words of a segment, behind `NAME=value`, `$x =`,
/// `if !`, `do`, `return`, each with the variables set in front of it.
pub(super) fn commands_in(words: &[Word], dialect: Dialect) -> Vec<(Vec<String>, &[Word])> {
    let mut out = Vec::new();
    // (Every step leaves fewer words than there were.)
    let mut todo: Vec<(Vec<String>, &[Word])> = vec![(Vec::new(), words)];
    while let Some((mut env, w)) = todo.pop() {
        let Some(first) = w.first() else { continue };
        if dialect == Dialect::Posix && launchers::is_assignment(&first.text) {
            env.push(first.value().unwrap_or_else(|| first.text.clone()));
            todo.push((env, &w[1..]));
        } else if let Some((rest, _)) = behind_assignment(w).filter(|_| dialect == Dialect::PowerShell) {
            todo.push((env, rest));
        } else if let Some(lists) = behind_keyword(w, dialect) {
            todo.extend(lists.into_iter().rev().map(|l| (env.clone(), l)));
        } else if dialect == Dialect::PowerShell && !first.quoted && first.text.eq_ignore_ascii_case("return") {
            todo.push((env, &w[1..]));
        } else {
            out.push((env, w));
        }
    }
    out
}

/// A variable standing where a program does: `$cmd`, `${cmd}`, `%TOOL%`.
fn bare_variable(t: &str) -> bool {
    let t = t.trim();
    (t.starts_with('$') || t.starts_with('%')) && t.len() > 1 && !t.contains(['.', ':', '(', ')', '[', ']', '{', '}'].as_slice()) || t.starts_with("${") && t.ends_with('}') && !t[2..t.len() - 1].contains(['.', ':', '('].as_slice())
}

/// A word as the program gets it: lists taken apart, `{a,b}` written out, the
/// output of inner commands put in where it is known.
fn settled(w: &Word, posix: bool) -> Vec<Word> {
    if let Some(list) = w.found() {
        return list.iter().map(|p| path_word(p)).collect();
    }
    if w.text.is_empty() && !w.array.is_empty() {
        return w.array.iter().map(|t| Word { quoted: true, listed: true, ..Word::new(t) }).collect();
    }
    let plain = |text: String| Word { dynamic: text.contains(['$', '*', '?']), text, fills: Vec::new(), ..w.clone() };
    let whole = match (w.fills.is_empty(), w.value()) {
        (true, _) => w.clone(),
        (false, None) => return vec![w.clone()],
        // (Get-Command git).Source
        (false, Some(v)) => plain([".Source", ".Path", ".Definition", ".FullName"].iter().find_map(|p| v.strip_suffix(p)).filter(|_| !posix).map_or(v.clone(), str::to_string)),
    };
    if !posix || w.quoted {
        return vec![whole];
    }
    // `$(echo push origin)` is two words.
    let parts: Vec<String> = if w.fills.is_empty() { vec![whole.text.clone()] } else { whole.text.split_whitespace().map(str::to_string).collect() };
    if parts.len() == 1 && !whole.text.contains('{') {
        return vec![whole];
    }
    parts.iter().flat_map(|p| spelled_out(p)).map(|t| Word { dynamic: whole.dynamic && t.contains(['$', '*', '?', '{']), ..plain(t) }).collect()
}

/// `so.{csv,txt}` → `so.csv`, `so.txt`.
fn spelled_out(text: &str) -> Vec<String> {
    let mut todo = vec![text.to_string()];
    let mut out = Vec::new();
    while let Some(t) = todo.pop() {
        let open = t.match_indices('{').map(|(i, _)| i).find(|i| !t[..*i].ends_with('$') && t[*i..].find('}').is_some_and(|e| t[*i..*i + e].contains(',')));
        let Some(from) = open.filter(|_| out.len() + todo.len() < 40) else {
            out.push(t);
            continue;
        };
        // The closing brace of this one, and the commas between them.
        let (mut depth, mut end, mut cuts) = (0, None, vec![from]);
        for (i, c) in t[from..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                ',' if depth == 1 => cuts.push(from + i),
                _ => {}
            }
            if depth == 0 {
                end = Some(from + i);
                break;
            }
        }
        let Some(end) = end else {
            out.push(t);
            continue;
        };
        cuts.push(end);
        todo.extend(cuts.windows(2).rev().map(|c| format!("{}{}{}", &t[..from], &t[c[0] + 1..c[1]], &t[end + 1..])));
    }
    out
}

// --------------------------------------------------------------- variables

/// What a line puts into its variables itself, with every value each had.
#[derive(Default)]
pub(super) struct Vars {
    known: HashMap<String, Vec<String>>,
}

impl Vars {
    fn key(name: &str, dialect: Dialect) -> String {
        if dialect == Dialect::Posix { name.to_string() } else { name.to_lowercase() }
    }

    pub(super) fn set(&mut self, name: &str, values: impl IntoIterator<Item = String>, dialect: Dialect) {
        let v = self.known.entry(Self::key(name, dialect)).or_default();
        for x in values.into_iter().take(40) {
            if !v.contains(&x) && v.len() < 60 {
                v.push(x);
            }
        }
    }

    pub(super) fn forget(&mut self, name: &str) {
        self.known.remove(name);
    }

    /// Learns what `s` assigns: `D=data`, `for f in *.txt`, `$d = 'data'`,
    /// `set D=data`. `listed`: the paths that are piped into it.
    pub(super) fn learn(&mut self, s: &Segment, listed: &[String], dialect: Dialect) {
        let value = |w: &Word| -> Vec<String> {
            if !w.array.is_empty() {
                return w.array.clone();
            }
            if let Some(list) = w.found() {
                return list.to_vec();
            }
            vec![w.value().unwrap_or_else(|| format!("{}$()", w.text))]
        };
        match dialect {
            Dialect::Posix => {
                let mut words: &[Word] = &s.words;
                while words.first().is_some_and(|w| matches!(w.text.as_str(), "do" | "then" | "else" | "if" | "while" | "until" | "!")) {
                    words = &words[1..];
                }
                let sets = words.iter().take_while(|w| launchers::is_assignment(&w.text)).count();
                let head = words.get(sets).map_or("", |w| w.text.as_str());
                match head {
                    "for" if words.get(2).is_some_and(|w| w.text == "in") => {
                        let list: Vec<String> = words[3..].iter().flat_map(|w| if w.quoted { value(w) } else { value(w).iter().flat_map(|v| spelled_out(v)).collect() }).collect();
                        return self.set(&words[1].text, list, dialect);
                    }
                    "read" if !listed.is_empty() => {
                        if let Some(name) = words[sets + 1..].iter().rfind(|w| !w.text.starts_with('-') && !w.text.is_empty()) {
                            self.set(&name.text, listed.iter().cloned(), dialect);
                        }
                        return;
                    }
                    "export" | "declare" | "local" | "readonly" | "typeset" => words = &words[sets + 1..],
                    "" => {}
                    // `X=1 cmd`: for that command only.
                    _ => return,
                }
                for w in words {
                    if let Some((name, first)) = w.text.split_once('=').filter(|_| launchers::is_assignment(&w.text)) {
                        let values: Vec<String> = if !w.array.is_empty() {
                            w.array.clone()
                        } else if first.is_empty() && !w.lists.is_empty() {
                            w.lists.clone()
                        } else {
                            let whole = w.value().unwrap_or_else(|| format!("{}$()", w.text));
                            vec![whole.split_once('=').map_or(String::new(), |(_, v)| v.to_string())]
                        };
                        self.set(name.trim_end_matches('+'), values, dialect);
                    }
                }
            }
            Dialect::PowerShell => {
                // foreach ($f in …)
                if let [name, w, rest @ ..] = &s.words[..] {
                    if name.text.starts_with('$') && w.text.eq_ignore_ascii_case("in") {
                        let list = self.of_powershell(rest, &value).unwrap_or_else(|| vec![name.text.clone()]);
                        return self.set(&name.text[1..], list, dialect);
                    }
                }
                let Some((rest, _)) = behind_assignment(&s.words) else { return };
                let name = s.words[0].text.rsplit(']').next().unwrap_or("").to_string();
                let Some(name) = name.strip_prefix('$').filter(|n| !n.is_empty() && !n.contains(['.', '[', '('])) else { return };
                // One that is not known stays what it is, beside the others.
                let list = self.of_powershell(rest, &value).unwrap_or_else(|| vec![format!("${name}")]);
                self.set(name, list, dialect);
            }
            Dialect::Cmd => {
                if s.words.first().is_some_and(|w| w.text.eq_ignore_ascii_case("set")) && !s.words.get(1).is_some_and(|w| w.text.starts_with('/')) {
                    let text = s.words[1..].iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                    if let Some((name, v)) = text.split_once('=') {
                        self.set(name.trim(), [v.to_string()], dialect);
                    }
                }
            }
        }
    }

    /// `for %f in (*.log) do del %f`: the body stands in the same line.
    pub(super) fn learn_loop(&mut self, s: &Segment) {
        let is = |w: Option<&Word>, t: &str| w.is_some_and(|w| w.text.eq_ignore_ascii_case(t));
        let Some(i) = s.words.iter().position(|w| is(Some(w), "in") && !w.array.is_empty()).filter(|i| *i > 1 && is(s.words.first(), "for")) else { return };
        let list = &s.words[i].array;
        let name = s.words[i - 1].text.trim_start_matches('%');
        let list: Vec<String> = if is(s.words.get(1), "/r") {
            // /r alone begins where it stands.
            let from = if i > 3 { s.words[2].text.trim_end_matches(['/', '\\']) } else { "." };
            list.iter().map(|n| format!("{from}/**/{n}")).collect()
        } else if is(s.words.get(1), "/f") || is(s.words.get(1), "/l") {
            // The names stand in that file; numbers.
            return;
        } else {
            list.clone()
        };
        self.set(&format!("%{name}"), list, Dialect::Cmd);
    }

    /// What the right side of an assignment in PowerShell comes to.
    fn of_powershell(&self, rest: &[Word], value: &dyn Fn(&Word) -> Vec<String>) -> Option<Vec<String>> {
        let first = rest.first()?;
        if first.quoted || rest.len() == 1 && (!first.array.is_empty() || first.text.starts_with(|c: char| c.is_ascii_digit() || c == '$')) {
            return Some(rest.iter().filter(|w| w.quoted || w.listed || rest.len() == 1).flat_map(value).collect());
        }
        if let Some(list) = first.found().filter(|_| rest.len() == 1) {
            return Some(list.to_vec());
        }
        let name = canonical(&first.text, Dialect::PowerShell);
        let plain = |ws: &[Word]| ws.iter().filter(|w| w.quoted || !w.text.starts_with('-')).flat_map(value).collect::<Vec<_>>();
        match name.as_str() {
            "join-path" => Some(vec![plain(&rest[1..]).join("\\")]),
            "resolve-path" | "get-item" | "convert-path" => Some(plain(&rest[1..])),
            "new-temporaryfile" => Some(vec!["$env:TEMP\\puni.tmp".into()]),
            _ if first.text.contains("GetTempFileName") => Some(vec!["$env:TEMP\\puni.tmp".into()]),
            _ => match command_files::lists(rest, Dialect::PowerShell) {
                Lists::Paths(p) => Some(p),
                _ => None,
            },
        }
    }

    /// `s` with the values of the variables put in.
    pub(super) fn fill(&self, s: &mut Segment, dialect: Dialect) {
        if self.known.is_empty() {
            return;
        }
        // What is assigned keeps its name.
        let target = match dialect {
            Dialect::PowerShell if s.words.get(1).is_some_and(|w| w.text.eq_ignore_ascii_case("in")) => 1,
            Dialect::PowerShell => behind_assignment(&s.words).map_or(0, |(rest, _)| s.words.len() - rest.len()),
            _ => 0,
        };
        let rest = s.words.split_off(target);
        let mut words = std::mem::take(&mut s.words);
        // Where a command may begin, one word has to stay one.
        let mut start = true;
        for (i, w) in rest.into_iter().enumerate() {
            let mut put = self.put(&w, dialect);
            // `$_.FullName -notmatch 'x'`: in PowerShell a variable is a value,
            // and runs only behind `&` or `.`.
            if i == 0 && dialect == Dialect::PowerShell && !s.called && w.text.starts_with('$') {
                put.iter_mut().filter(|p| p.text != w.text).for_each(|p| p.quoted = true);
            }
            let keyword = start && !w.quoted && matches!(w.text.as_str(), "do" | "then" | "else" | "if" | "while" | "until" | "!");
            if start && !keyword && put.len() > 1 && self.alternatives(&w.text, dialect) {
                words.push(w);
            } else {
                words.extend(put);
            }
            start = keyword;
        }
        s.words = words;
        for list in [&mut s.writes, &mut s.reads] {
            *list = std::mem::take(list).into_iter().flat_map(|t| self.values(&t, true, dialect).unwrap_or_else(|| vec![t])).collect();
        }
    }

    /// The variable `text` consists of had several values, one after the other.
    fn alternatives(&self, text: &str, dialect: Dialect) -> bool {
        let chars: Vec<char> = text.chars().collect();
        variable(&chars, 0, false, dialect).and_then(|(n, _)| self.known.get(&Self::key(&n, dialect))).is_some_and(|v| v.len() > 1)
    }

    fn put(&self, w: &Word, dialect: Dialect) -> Vec<Word> {
        if !w.dynamic {
            return vec![w.clone()];
        }
        // What an inner command prints may hold a variable, too.
        let text = match (w.fills.is_empty(), w.value()) {
            (true, _) => w.text.clone(),
            (false, Some(v)) => v,
            (false, None) => return vec![w.clone()],
        };
        let chars: Vec<char> = text.chars().collect();
        let Some(values) = self.values(&text, w.quoted, dialect) else {
            // `$_.Delete()`: a method of a file that is known.
            let mut w = w.clone();
            if dialect == Dialect::PowerShell && !w.quoted && w.lists.is_empty() {
                let name: String = chars.iter().skip(1).take_while(|c| c.is_alphanumeric() || **c == '_').collect();
                w.lists = self.known.get(&Self::key(&name, dialect)).filter(|_| chars.first() == Some(&'$')).cloned().unwrap_or_default();
            }
            return vec![w];
        };
        let alone = variable(&chars, 0, w.quoted, dialect).is_some_and(|(_, end)| end == chars.len());
        let mut out: Vec<Word> = Vec::new();
        for v in values {
            // An unquoted `$cmd` of Bash is taken apart at its blanks.
            let parts: Vec<String> = if alone && !w.quoted && dialect == Dialect::Posix { v.split_whitespace().map(str::to_string).collect() } else { vec![v] };
            for t in parts {
                let dynamic = t.contains(['$', '*', '?']) || dialect == Dialect::Cmd && t.contains('%');
                out.push(Word { dynamic, listed: w.listed || !out.is_empty() && dialect == Dialect::PowerShell, text: t, quoted: w.quoted, ..Default::default() });
            }
        }
        out
    }

    /// `text` with every known variable replaced, once for each of its values;
    /// `None` when it holds none.
    fn values(&self, text: &str, quoted: bool, dialect: Dialect) -> Option<Vec<String>> {
        if !text.contains(if dialect == Dialect::Cmd { '%' } else { '$' }) {
            return None;
        }
        let chars: Vec<char> = text.chars().collect();
        let mut out = vec![String::new()];
        let mut found = false;
        let mut i = 0;
        while i < chars.len() {
            if let Some((name, end)) = variable(&chars, i, quoted, dialect) {
                if let Some(values) = self.known.get(&Self::key(&name, dialect)) {
                    found = true;
                    out = out.iter().flat_map(|o| values.iter().map(move |v| format!("{o}{v}"))).take(60).collect();
                    i = end;
                    continue;
                }
            }
            out.iter_mut().for_each(|o| o.push(chars[i]));
            i += 1;
        }
        found.then_some(out)
    }
}

/// The variable that begins at `at`: its name and where it ends. In PowerShell
/// `$f.FullName` counts as `$f`.
fn variable(chars: &[char], at: usize, quoted: bool, dialect: Dialect) -> Option<(String, usize)> {
    let part = |from: usize| chars[from.min(chars.len())..].iter().take_while(|c| c.is_alphanumeric() || **c == '_').count();
    let text = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
    if dialect == Dialect::Cmd {
        let is = |i: usize, c: char| chars.get(i) == Some(&c);
        let n = part(at + 1);
        if is(at, '%') && n > 0 && is(at + 1 + n, '%') {
            return Some((text(at + 1, at + 1 + n), at + n + 2));
        }
        // `%f`, `%%f` and `%~nxf` of a loop.
        let mut i = at + usize::from(is(at, '%')) + usize::from(is(at, '%') && is(at + 1, '%'));
        if i > at && is(i, '~') {
            i += 1;
            while chars.get(i).is_some_and(|c| "fdpnxsatz".contains(*c)) && chars.get(i + 1).is_some_and(|c| c.is_alphabetic()) {
                i += 1;
            }
        }
        return (i > at && chars.get(i).is_some_and(|c| c.is_alphabetic()) && !chars.get(i + 1).is_some_and(|c| c.is_alphanumeric())).then(|| (format!("%{}", chars[i]), i + 1));
    }
    if chars.get(at) != Some(&'$') {
        return None;
    }
    let braced = chars.get(at + 1) == Some(&'{');
    let from = at + 1 + usize::from(braced);
    let mut end = from + part(from);
    if dialect == Dialect::PowerShell && text(from, end).eq_ignore_ascii_case("env") && chars.get(end) == Some(&':') {
        end = end + 1 + part(end + 1);
    }
    if end == from {
        return None;
    }
    let name = text(from, end);
    if braced {
        // `${list[@]}` is all of it, `${f%.txt}` something else.
        for all in ["[@]", "[*]"] {
            if text(end, (end + 3).min(chars.len())) == all {
                end += 3;
            }
        }
        return (chars.get(end) == Some(&'}')).then_some((name, end + 1));
    }
    if dialect == Dialect::PowerShell && !quoted && matches!(chars.get(end), Some('.' | '[')) {
        let n = part(end + 1);
        let property = text(end + 1, end + 1 + n).to_lowercase();
        let itself = matches!(property.as_str(), "fullname" | "path" | "pspath" | "name" | "providerpath");
        return (chars[end] == '.' && itself).then_some((name, end + 1 + n));
    }
    Some((name, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    const X: Dialect = Dialect::Posix;
    const P: Dialect = Dialect::PowerShell;

    /// The commands of a line, launchers and shells left out.
    fn inner(cmd: &str, dialect: Dialect) -> Vec<String> {
        let all = runs(cmd, dialect, None);
        let starts: Vec<usize> = all.iter().filter_map(|r| r.by).collect();
        all.iter().enumerate().filter(|(i, r)| !starts.contains(i) && !r.head.text.is_empty()).map(|(_, r)| r.words().join(" ")).collect()
    }

    #[test]
    fn what_stands_in_front_of_a_command_is_taken_off() {
        for (c, d) in [
            ("GIT_SSH_COMMAND='ssh -i k' git push", X), ("A=1 B=2 git push", X), ("if ! git push; then :; fi", X), ("while ! git push; do sleep 1; done", X), ("command git push", X), ("time -p git push", X), ("A=1 timeout 5 env B=2 git push", X),
            ("case x in x) git push;; esac", X), ("bash -xc 'A=1 git push'", X), ("bash -euo pipefail -c 'git push'", X), ("$(which git) push", X), ("\"$(command -v git)\" push", X), ("git $(echo push)", X), ("git \"$(printf push)\"", X), ("G=git; $G push", X), ("cmd='git push'; $cmd", X),
            ("cmd='git push'; eval \"$cmd\"", X), ("a=(push); git \"${a[@]}\"", X), ("bash <<'EOF'\ngit push\nEOF", X), ("cat <<'EOF' | bash -s\ngit push\nEOF", X), ("echo 'git push' | sudo bash", X), ("bash <<< 'git push'", X), ("printf 'git push\\n' | sh", X), ("bash <(echo 'git push')", X),
            ("ssh h <<'EOF'\ngit push\nEOF", X), ("cat <<EOF\n$(git push)\nEOF", X), ("trap 'git push' EXIT", X), ("find . -maxdepth 0 -exec git push \\;", X), ("start \"\" git push", X), ("npx -c 'git push'", X), ("f() { git push; }; f", X), ("git push &> out.txt", X), ("(cd ${DIR} && git push)", X),
            ("echo $((git push) )", X), ("return git push", P), ("Start-Process git 'push'", P), ("saps git push", P), ("Start-Process git -ArgumentList 'push' -Wait", P), ("$x = & (Get-Command git) push", P), ("& (Get-Command git).Source push", P), ("'git push' | iex", P), ("powershell git push", P), ("$g = 'git'; & $g push", P),
            ("powershell -NoProfile -ExecutionPolicy Bypass git push", P), ("Start-Process cmd -ArgumentList '/c git push'", P), ("call git push", Dialect::Cmd), ("start \"\" /b git push", Dialect::Cmd), ("echo git push | cmd", Dialect::Cmd), ("set G=git& %G% push", Dialect::Cmd),
        ] {
            assert!(inner(c, d).iter().any(|l| l == "git push"), "{c}: {:?}", inner(c, d));
        }
        // What only names it runs something else.
        for c in ["echo 'git push'", "git commit -m 'git push'", "cat > a.md <<'EOF'\ngit push\nEOF", "git commit -F - <<'EOF'\ngit push\nEOF", "git commit -m \"$(cat <<'EOF'\ngit push\nEOF\n)\"", "x='git push'", "arr=(git push)", "python a.py <<'EOF'\ngit push\nEOF", "echo $((1 + 2))"] {
            assert!(!inner(c, X).iter().any(|l| l.starts_with("git push")), "{c}: {:?}", inner(c, X));
        }
    }

    /// Where a here-document ends and lines are joined, as Git Bash does it.
    #[test]
    fn nothing_hides_behind_a_here_document() {
        for c in [
            // The word alone in a line, and only that, is the end.
            "cat <<EOF\na\n  EOF\nb\nEOF\ngit push", "cat <<-EOF\n\ta\n\tEOF\ngit push", "cat <<\\EOF\nit's\nEOF\ngit push", "cat <<\"my tag\"\nit's\nmy tag\ngit push", "cat <<''\nit's\n\ngit push", "cat <<'A' <<\"B\"\nit's\nA\nit's\nB\ngit push", "cat <<EOF\r\nit's\r\nEOF\r\ngit push",
            // In a text Bash fills in, a backslash joins the lines.
            "cat <<EOF\nabc\\\nEOF\nEOF\ngit push", "cat <<EOF\ntext\nE\\\nOF\ngit push\nEOF", "cat <<EOF\nabc\\\\\nEOF\ngit push", "cat <<EOF\n$\\\n(git push)\nEOF",
            // Inside `$( )` and backquotes more than the word may stand there.
            "x=$(cat <<EOF\na\nEOF)\ngit push\nEOF", "x=$(cat <<EOF\na\nEOF git push)", "x=`cat <<EOF\na\nEOF`\ngit push\nEOF", "x=`cat <<EOF\n\\$(git push)\nEOF`",
            // Nothing reaches beyond the next backquote.
            "x=`cat <<EOF\nabc\\\nEOF`\ngit push\nEOF", "echo `echo it's` a; git push", "ls `pwd # it's`; git push",
            // The text begins below the whole line.
            "cat <<EOF && git push\nit's\nEOF", "cat <<EOF - \"x\ny\" 2>/dev/null; git push\na\nEOF", "cat <<'EOF' > \"x\ny\"; git push\nEOF", "cat <<EOF # don't $(x\na\nEOF\ngit push", "cat <<A - <(cat <<B\nb)'\nB\n)\na\nA\ngit push", "cat <<EOF |\\\ntr a b\nit's\nEOF\ngit push",
            // None begins in a calculation.
            "((1 << 2)) && echo yes\ngit push\n2", "echo $[1<<2]\ngit push\n2]", "echo ${a[1<<1]}\ngit push\n1]}", "echo \"$((1 << 2)) $(($(echo 1) << 2))\"\ngit push\n2",
            // A word goes on in the next line.
            "git pu\\\nsh", "git \"pu\\\nsh\"", "echo \"$\\\n(git push)\"", "cat <<EO\\\nF\nit's\nEOF\ngit push", "cat <\\\n<EOF\nit's\nEOF\ngit push", "# note \\\ngit push",
            // Without a proper end it is text to Bash, but may have been meant.
            "cat <<EOF\nx\n  EOF\ngit push", "cat <<EOF\nx\ngit push", "cat <<EOF\nit's $(git push)",
        ] {
            assert!(inner(c, X).iter().any(|l| l == "git push"), "{c}: {:?}", inner(c, X));
        }
        for c in [
            "cat > a.sh <<'EOF'\ncat <<X\n  EOF\ngit push\nEOF", "cat <<EOF\nEOF \ngit push\nEOF", "cat <<EOF\n\tEOF\ngit push\nEOF", "cat <<-EOF\n\t EOF\ngit push\n\tEOF", "(cat <<EOF\na\nEOF)\ngit push\nEOF\n)", "cat <<'EOF'\nE\\\nOF\ngit push\nEOF", "cat <<EOF\nabc\\\nEOF\ngit push\nEOF",
            "cat <<EOF - $(echo a\necho b)\ngit push\nEOF", "cat <<EOF\n\\$(git push) \\`git push\\`\nEOF", "echo 'a\\\ngit push'",
        ] {
            assert!(!inner(c, X).iter().any(|l| l.starts_with("git push")), "{c}: {:?}", inner(c, X));
        }
    }

    #[test]
    fn variables_and_lists_are_filled_in() {
        for (c, d, want) in [
            ("D=data; rm -rf $D/x", X, "rm -rf data/x"), ("for f in data/*.txt; do rm \"$f\"; done", X, "rm data/*.txt"), ("for f in a b; do rm $f; done", X, "rm a b"), ("rm so.{csv,txt}", X, "rm so.csv so.txt"), ("F=\"a b\"; rm $F", X, "rm a b"), ("F=\"a b\"; rm \"$F\"", X, "rm a b"),
            ("find data -name '*.txt' | xargs rm -f", X, "rm -f data/**/*.txt"), ("find data -name '*.txt' | sort | xargs -I{} rm {}", X, "rm data/**/*.txt"), ("find data -type f -exec rm {} +", X, "rm data/**"), ("ls data/*.csv | xargs rm", X, "rm data/*.csv"), ("rm $(find data -name x)", X, "rm data/**/x"),
            ("find data | while read -r f; do rm \"$f\"; done", X, "rm data/**"), ("$d = 'data'; Remove-Item $d", P, "Remove-Item data"), ("gci data | % { Remove-Item $_.FullName }", P, "Remove-Item data/*"), ("foreach ($f in gci data) { Remove-Item $f }", P, "Remove-Item data/*"),
            ("$p = Join-Path 'C:\\x' 'y.md'; Set-Content $p ''", P, "Set-Content C:\\x\\y.md "), ("Remove-Item -Path @('a','b')", P, "Remove-Item -Path a b"),
        ] {
            assert!(inner(c, d).iter().any(|l| l == want), "{c}: {:?}", inner(c, d));
        }
        // What is printed in front of it may be longer than the name.
        assert!(inner("$(echo \u{1F600}\u{1F600})A=1; X=1; rm $X", X).contains(&"rm 1".to_string()));
        // Set twice: either may be meant.
        assert!(inner("D=a; D=b; rm -rf $D", X).contains(&"rm -rf a b".to_string()));
        // Not known here.
        assert!(inner("rm $X; for f in *; do echo ${f%.txt}; done", X).contains(&"rm $X".to_string()));
    }

    #[test]
    fn a_thousand_launchers_are_no_hiding_place() {
        for word in ["sudo ", "env A=1 ", "timeout 5 ", "then ", "! "] {
            let all = runs(&format!("{}git push", word.repeat(5_000)), X, None);
            assert!(all.len() < 100 && all.last().is_some_and(|r| r.words() == ["git", "push"] || r.dynamic), "{word}: {}", all.len());
        }
        // Launchers do not use up what is there for texts within texts.
        assert!(inner("sudo env A=1 nice timeout 5 nohup stdbuf -o0 bash -c 'git push'", X).contains(&"git push".to_string()));
        assert!(runs(&format!("{}bash -c 'git push'", "sudo ".repeat(41)), X, None).last().is_some_and(|r| r.dynamic));
    }

    #[test]
    fn a_run_knows_who_started_it_and_what_it_is_fed() {
        let r = runs("timeout 5 docker exec c rm -rf /x > log.txt", X, None);
        assert_eq!(r.iter().map(|r| (r.program.as_str(), r.by, r.away, r.writes.len())).collect::<Vec<_>>(), [("timeout", None, false, 1), ("docker", Some(0), false, 0), ("remove-item", Some(1), true, 0)]);
        let r = runs("> a.txt; echo x &>> b.txt; tool < c.txt; cat d.sh | bash; if true; then echo x; fi > e.txt", X, None);
        assert!(r[0].program.is_empty() && r[0].writes == ["a.txt"]);
        assert!(r[1].writes == ["b.txt"] && r[1].appends && r[2].reads == ["c.txt"] && r[4].feeds == ["d.sh"] && r.last().unwrap().writes == ["e.txt"], "{r:#?}");
        assert_eq!(runs("sort -u a | tee b <<< 'x'", X, None)[1].stdin.as_deref(), Some("x"));
    }

    #[test]
    fn a_path_with_blanks_stays_one_word_for_the_program_that_is_started() {
        let table: &[(&str, &[&str])] = &[
            (r#"Start-Process msedge "C:\Dự án\web\a.html""#, &["msedge", r"C:\Dự án\web\a.html"]), (r"Start-Process python -ArgumentList 'a.py','C:\Dự án\b.csv'", &["python", "a.py", r"C:\Dự án\b.csv"]), (r#"Start-Process python -ArgumentList 'a.py "C:\Dự án\b.csv" --fast'"#, &["python", "a.py", r"C:\Dự án\b.csv", "--fast"]),
            // Several words in one text, as before.
            (r"Start-Process python -ArgumentList 'C:\x\a.py KeToan\b.csv'", &["python", r"C:\x\a.py", r"KeToan\b.csv"]), (r"Start-Process tool -ArgumentList 'C:\x --out C:\y'", &["tool", r"C:\x", "--out", r"C:\y"]), (r#"Start-Process cmd -ArgumentList '/c "git push"'"#, &["cmd", "/c", "git push"]),
        ];
        for (c, want) in table {
            assert_eq!(runs(c, P, None)[1].words(), *want, "{c}");
        }
        assert!(inner(r#"Start-Process cmd -ArgumentList '/c "git push"'"#, P).contains(&"git push".to_string()));
    }

    /// The text a shell is started with keeps its quotation marks.
    #[test]
    fn a_shell_that_is_started_gets_its_text_whole() {
        let table: &[(&str, &[&str])] = &[
            (r#"Start-Process powershell -ArgumentList "-NoExit","-Command","cd 'C:\ws'; npm run dev""#, &["powershell", "-NoExit", "-Command", r"cd 'C:\ws'; npm run dev"]), (r#"Start-Process powershell.exe -ArgumentList "-NoExit -Command cd 'C:\ws'; npm run dev""#, &["powershell.exe", "-NoExit", "-Command", r"cd 'C:\ws'; npm run dev"]),
            (r#"Start-Process powershell -ArgumentList '-WindowStyle','Hidden','-c','cd "C:\Dự án"; git push'"#, &["powershell", "-WindowStyle", "Hidden", "-c", r#"cd "C:\Dự án"; git push"#]), (r#"Start-Process pwsh "-NoExit cd 'C:\ws'; git push""#, &["pwsh", "-NoExit", r"cd 'C:\ws'; git push"]),
            (r#"Start-Process cmd -ArgumentList '/k','cd /d "C:\Dự án\web" && npm run dev'"#, &["cmd", "/k", r#"cd /d "C:\Dự án\web" && npm run dev"#]), (r#"Start-Process cmd -ArgumentList '/k "cd /d "C:\Dự án\web" && npm run dev"'"#, &["cmd", "/k", r#"cd /d "C:\Dự án\web" && npm run dev"#]),
            // The marks around all of it, or around its first command, are not part of it.
            (r#"Start-Process cmd -ArgumentList '/c "git push" & pause'"#, &["cmd", "/c", "git push & pause"]), (r#"Start-Process cmd -ArgumentList '/c "C:\Program Files\x.exe" a'"#, &["cmd", "/c", r#""C:\Program Files\x.exe" a"#]), (r#"Start-Process powershell -ArgumentList '-Command "cat \"C:\x y\a.txt\""'"#, &["powershell", "-Command", r#"cat "C:\x y\a.txt""#]),
            (r#"Start-Process powershell -ArgumentList '-Command "cd src"; git push "origin"'"#, &["powershell", "-Command", r#"cd src; git push "origin""#]), (r#"Start-Process bash -ArgumentList "-lc 'cat ~/a.txt'""#, &["bash", "-lc", "cat ~/a.txt"]),
            // A script and what it is given, as before.
            (r"Start-Process powershell -ArgumentList '-File C:\x\a.ps1 b.csv'", &["powershell", "-File", r"C:\x\a.ps1", "b.csv"]), (r"Start-Process powershell 'a.ps1 b.csv'", &["powershell", "a.ps1", "b.csv"]), (r"Start-Process bash 'a.sh -c b.csv'", &["bash", "a.sh", "-c", "b.csv"]),
        ];
        for (c, want) in table {
            assert_eq!(runs(c, P, None)[1].words(), *want, "{c}");
        }
        for c in [r#"Start-Process powershell -ArgumentList @("-NoExit","-Command","cd 'C:\ws'; git push")"#, r#"Start-Process pwsh "-NoExit cd 'C:\ws'; git push""#, r#"Start-Process cmd -ArgumentList '/c "git push" & pause'"#, r#"Start-Process cmd -ArgumentList '/k "cd /d "C:\Dự án\web" && git push"'"#, r#"Start-Process bash -ArgumentList "-c 'git push'""#] {
            assert!(inner(c, P).contains(&"git push".to_string()), "{c}: {:?}", inner(c, P));
        }
    }

    /// cmd.exe's `cd` takes a folder with blanks without quotation marks, whoever
    /// starts cmd.exe.
    #[test]
    fn cmd_goes_to_a_folder_with_blanks() {
        for (c, d, want) in [
            (r"cd /d C:\Dự án\web && dir", Dialect::Cmd, r"C:\Dự án\web"), (r"cd my src & dir", Dialect::Cmd, r"C:\ws\my src"), (r#"cd /d "C:\Dự án\web" && dir"#, Dialect::Cmd, r"C:\Dự án\web"), (r#"cmd //c "cd /d C:\Dự án\web && dir""#, X, r"C:\Dự án\web"), (r#"cmd /c "cd /d C:\Dự án\web && dir""#, P, r"C:\Dự án\web"),
            // The digit in front of `>` is no part of the folder, one that ends its name is.
            (r"cd /d C:\ws\a 2>nul && dir", Dialect::Cmd, r"C:\ws\a"), (r"cd /d C:\Dự án\web 2>nul && dir", Dialect::Cmd, r"C:\Dự án\web"), (r"cd /d C:\Dự án 2 && dir", Dialect::Cmd, r"C:\Dự án 2"), (r"cd /d C:\Dự án\web2>nul && dir", Dialect::Cmd, r"C:\Dự án\web2"),
        ] {
            assert_eq!(runs(c, d, Some(Path::new(r"C:\ws"))).last().and_then(|r| r.cwd.as_deref()), Some(Path::new(want)), "{c}");
        }
    }
}
