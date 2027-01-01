//! What a call runs besides the commands it is given itself: scripts in files,
//! text fed to an interpreter, the scripts of a package.json, the recipes of a
//! Makefile or justfile, and what those run in turn. Shell scripts become
//! commands like those that were typed, so every check sees them; programs in
//! other languages are read for what they start and write ([`super::code`]).
//!
//! A file that the same line writes first is judged by what is written, not by
//! what lies on the disk before the line has run.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::actions::Command;
use super::code::{self, Filled, Lang};
use crate::coding::command_files::{file, fits, only_checks, script_at, there, written, Effect, Put, INTERPRETERS};
use crate::coding::command_risk::{program_name, Dialect, Run, Word};
use crate::coding::command_runs::{package_json, script_of_shell};
use crate::coding::launchers;

/// Where a command comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// The call itself: typed, in a heredoc, behind `-c`.
    Typed,
    /// A script file that the call runs.
    Script,
    /// A script of package.json, a recipe: what the project does by itself.
    Project,
    /// A program in another language starts it.
    Code,
}

/// A program in another language that a call runs.
pub(super) struct Program {
    pub text: String,
    /// Its file; `None` when it was given with the command.
    pub file: Option<PathBuf>,
    /// Where it stands, or the command it was given with.
    pub from: Option<Source>,
    pub files: Vec<Effect>,
    /// What it puts into files, as far as its text tells.
    pub puts: Vec<Filled>,
    /// What to call it in a refusal.
    pub name: String,
    pub by: Origin,
}

/// Something found to run.
struct Piece {
    text: String,
    how: How,
    file: Option<PathBuf>,
    cwd: Option<PathBuf>,
    origin: Origin,
    name: String,
    /// What it is given behind its name.
    args: Vec<String>,
    from: Option<Source>,
}

/// Where a script stands: its file, and its text there when that is a part of
/// it (one of `package.json`).
pub(super) type Source = (PathBuf, Option<String>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    Shell(Dialect),
    Code(Lang),
}

/// Scripts within scripts are followed so far, and so many in all.
const DEEPEST: usize = 5;
const MOST: usize = 60;

/// The commands and programs `typed` runs, itself first.
pub(super) fn unfold(typed: Vec<Command>) -> (Vec<Command>, Vec<Program>) {
    let mut u = Unfold { commands: typed, programs: Vec::new(), seen: HashSet::new(), put: HashMap::new() };
    let mut i = 0;
    while i < u.commands.len() && u.seen.len() < MOST {
        if u.commands[i].depth < DEEPEST {
            u.follow(i);
        }
        i += 1;
    }
    (u.commands, u.programs)
}

struct Unfold {
    commands: Vec<Command>,
    programs: Vec<Program>,
    seen: HashSet<String>,
    /// What the line has written so far.
    put: HashMap<String, Put>,
}

fn key(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/").to_lowercase()
}

impl Unfold {
    fn follow(&mut self, i: usize) {
        let (runs, cwd, depth, origin, from) = (self.commands[i].runs.clone(), self.commands[i].cwd.clone(), self.commands[i].depth, self.commands[i].origin, self.commands[i].from.clone());
        for r in runs.iter().filter(|r| !r.away) {
            let here = r.cwd.clone().or(cwd.clone());
            for p in self.pieces(r, here.as_deref()) {
                self.take(p, depth + 1, origin, from.as_ref());
            }
            for (path, what, adds) in written(r, cwd.as_deref()) {
                let old = self.text(&path, 0).filter(|_| adds);
                let what = match (what, old) {
                    (Put::Text(t), Some(old)) => Put::Text(format!("{}\n{t}", old.trim_end_matches('\n'))),
                    (what, _) => what,
                };
                self.put.insert(key(&path), what);
            }
        }
    }

    /// `by`, `from`: whose the command is that runs it, and where that stands.
    fn take(&mut self, p: Piece, depth: usize, by: Origin, from: Option<&Source>) {
        // The same once only, however often it is run.
        if !self.seen.insert(format!("{:?} {:?} {:?} {}", p.how, p.cwd, p.args, p.file.as_deref().map_or_else(|| p.text.clone(), key))) {
            return;
        }
        // What a program or the project itself starts stays theirs.
        let origin = if p.origin == Origin::Script && by == Origin::Project { by } else { p.origin };
        match p.how {
            How::Shell(d) => {
                let text = p.file.as_deref().map_or(p.text.clone(), |f| given(&in_its_folder(&p.text, f, d), &p.args, d));
                let mut c = Command::of(text, p.cwd, d, origin, p.name, depth);
                c.from = p.from;
                self.commands.push(c);
            }
            How::Code(lang) => {
                let done = code::read_with(&p.text, lang, p.cwd.as_deref(), p.file.as_deref(), &p.args);
                for s in done.starts {
                    let dir = s.dir.as_deref().and_then(|d| file(d, Dialect::PowerShell, p.cwd.as_deref())).map(|(d, _)| d).or(p.cwd.clone());
                    let d = if s.words { Dialect::Posix } else { super::actions::dialect_of(&s.text, None) };
                    self.commands.push(Command::of(s.text, dir, d, Origin::Code, p.name.clone(), depth));
                }
                let mut files = done.files;
                // It writes somewhere, and runs in a folder that may be closed.
                files.extend(p.cwd.filter(|_| done.unseen).map(|path| Effect { role: crate::coding::command_files::Role::Maybe, path, some: true, ..Effect::default() }));
                // `node -e "…"` in a script of the project is the project's own.
                let (by, from) = match &p.file {
                    None => (by, from.cloned()),
                    Some(f) => (origin, Some((f.clone(), None))),
                };
                self.programs.push(Program { by, from, text: p.text, file: p.file, files, puts: done.puts, name: p.name });
            }
        }
    }

    /// What a file holds when it is run: what the line wrote into it, else what
    /// is there. `None`: not known.
    fn text(&self, p: &Path, depth: usize) -> Option<String> {
        match self.put.get(&key(p)) {
            Some(Put::Text(t)) => Some(t.clone()),
            Some(Put::Of(q)) if depth < 5 => self.text(q, depth + 1),
            Some(_) => None,
            None => {
                let m = std::fs::metadata(p).ok()?;
                (m.is_file() && m.len() < 256_000).then(|| std::fs::read(p).ok())?.and_then(|b| crate::tools::text_file::decode(&b).ok()).map(|(t, _)| t)
            }
        }
    }

    fn there(&self, p: &Path) -> bool {
        self.put.contains_key(&key(p)) || p.is_file()
    }

    /// Everything `r` runs that is not among its line's commands.
    fn pieces(&self, r: &Run, here: Option<&Path>) -> Vec<Piece> {
        let mut out = self.from_files(r, here);
        out.extend(inline(r, here));
        out.extend(package_scripts(r, here).into_iter().map(|s| Piece { how: How::Shell(shell_of_scripts(&s.text)), text: s.text, file: None, from: Some((s.dir.join("package.json"), Some(s.stands))), cwd: Some(s.dir), origin: Origin::Project, name: s.name, args: Vec::new() }));
        out.extend(self.recipes(r, here));
        out
    }

    /// The script files `r` runs, found as the shell finds them.
    fn from_files(&self, r: &Run, here: Option<&Path>) -> Vec<Piece> {
        let name = launchers::program(&r.head.text);
        let args: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
        // ('a.ps1' alone is a text in PowerShell: it runs behind `&`.)
        if only_checks(&name, &r.args) || r.dialect == Dialect::PowerShell && r.head.quoted && !r.called {
            return Vec::new();
        }
        // Its name as written, how it runs when the name does not tell, and
        // where its own arguments begin.
        let mut named: Vec<(String, Option<How>, usize)> = Vec::new();
        let shell = match name.as_str() {
            "powershell" | "pwsh" => Some(Dialect::PowerShell),
            "cmd" => Some(Dialect::Cmd),
            "bash" | "sh" | "zsh" | "dash" | "ash" | "ksh" => Some(Dialect::Posix),
            _ => None,
        };
        let fed = || r.reads.iter().chain(&r.feeds).cloned();
        // bash -c "$(cat push.sh)", iex (gc push.ps1 -Raw)
        let put_in = || r.args.iter().flat_map(|w| w.shows.iter().cloned());
        if let Some(d) = shell {
            match script_of_shell(&name, &r.args) {
                Some(w) => named.push((w.text.clone(), Some(How::Shell(d)), args.iter().position(|a| *a == w.text).map_or(0, |i| i + 1))),
                None if put_in().next().is_some() => named.extend(put_in().map(|f| (f, Some(How::Shell(d)), args.len()))),
                None if !args.iter().any(|a| a.starts_with("-c") || a.eq_ignore_ascii_case("/c")) => named.extend(fed().map(|f| (f, Some(How::Shell(d)), args.len()))),
                None => {}
            }
        } else if matches!(name.as_str(), "source" | "." | "eval" | "iex" | "invoke-expression") {
            let whole = args.is_empty() || put_in().next().is_some();
            named.extend(args.first().filter(|a| !whole && !a.is_empty() && matches!(name.as_str(), "source" | ".")).map(|a| (a.to_string(), Some(How::Shell(r.dialect)), 1)));
            named.extend(put_in().chain(fed().filter(|_| args.is_empty())).map(|f| (f, Some(How::Shell(r.dialect)), args.len())));
        } else if INTERPRETERS.contains(&name.as_str()) {
            let how = Lang::of_program(&name).map(How::Code);
            match (script_at(&name, &r.args), launchers::module(&args)) {
                (Some((k, false)), _) => named.push((args[k].to_string(), how, k + 1)),
                (Some(_), _) => named.extend(put_in().map(|f| (f, how, args.len()))),
                // python -m lib.push
                (None, Some(k)) => {
                    let m = args.get(k + 1).map(|m| m.replace('.', "/")).unwrap_or_default();
                    named.extend([format!("{m}.py"), format!("{m}/__main__.py")].map(|f| (f, how, k + 2)));
                }
                (None, None) if r.stdin.is_none() => named.extend(fed().map(|f| (f, how, args.len()))),
                _ => {}
            }
        } else if matches!((name.as_str(), args.first()), ("go", Some(&"run")) | ("coverage", Some(&"run")) | ("pm2", Some(&"start"))) || matches!(name.as_str(), "nodemon" | "ts-node-dev" | "electron" | "cprofile" | "pdb" | "trace" | "debugpy") {
            let script = |a: &str| Path::new(a).extension().and_then(|e| e.to_str()).is_some_and(|e| Lang::of_ext(&e.to_ascii_lowercase()).is_some());
            named.extend(args.iter().enumerate().find(|(_, a)| !a.starts_with('-') && script(a)).map(|(i, a)| (a.to_string(), None, i + 1)));
        } else if !r.dynamic && r.method.is_none() {
            // `./push.sh`, `.\deploy`, `tool.py`; cmd.exe also looks here for `deploy`.
            let t = r.head.text.as_str();
            let script = Path::new(t).extension().and_then(|e| e.to_str()).is_some_and(|e| shell_of(&e.to_ascii_lowercase()).is_some() || Lang::of_ext(&e.to_ascii_lowercase()).is_some());
            if t.contains(['/', '\\']) || script || r.dialect == Dialect::Cmd && !t.is_empty() {
                named.push((t.to_string(), None, 0));
            }
        }
        let mut out = Vec::new();
        for (raw, how, from) in named {
            let Some((path, false)) = file(&raw, r.dialect, here) else { continue };
            for found in self.found(&path, how) {
                let low = key(&found);
                // Installed programs are not looked into.
                if low.contains("/node_modules/") || low.contains("/site-packages/") {
                    continue;
                }
                let Some(text) = self.text(&found, 0) else { continue };
                let ext = found.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                let Some(how) = shell_of(&ext).map(How::Shell).or_else(|| Lang::of_ext(&ext).map(How::Code)).or_else(|| told(&text)).or(how).or((ext.is_empty() || ext == "command").then_some(How::Shell(Dialect::Posix))) else { continue };
                out.push(Piece { text, how, cwd: here.map(Path::to_path_buf), origin: Origin::Script, name: found.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), args: r.args.get(from..).unwrap_or(&[]).iter().map(|w| w.text.clone()).collect(), from: Some((found.clone(), None)), file: Some(found) });
            }
        }
        out
    }

    /// The files a name stands for: also without its extension, and with wildcards.
    fn found(&self, path: &Path, how: Option<How>) -> Vec<PathBuf> {
        if path.to_string_lossy().contains(['*', '?']) {
            return there(path, false, false).into_iter().filter(|p| p.is_file()).take(10).collect();
        }
        if self.there(path) {
            return vec![path.to_path_buf()];
        }
        // `node server`, `node .`
        if how == Some(How::Code(Lang::Js)) {
            let with = |e: &str| PathBuf::from(format!("{}.{e}", path.display()));
            let main = path.is_dir().then(|| package_json(path).and_then(|v| v["main"].as_str().map(|m| path.join(m)))).flatten();
            return [Some(with("js")), Some(with("ts")), main, Some(path.join("index.js")), Some(path.join("index.ts"))].into_iter().flatten().find(|p| self.there(p)).into_iter().collect();
        }
        if path.extension().is_some() {
            return Vec::new();
        }
        ["ps1", "bat", "cmd", "sh"].iter().map(|e| path.with_extension(e)).find(|p| self.there(p)).into_iter().collect()
    }

    /// The recipes of a named (or the first) target.
    fn recipes(&self, r: &Run, here: Option<&Path>) -> Vec<Piece> {
        let program = launchers::program(&r.head.text);
        let make = matches!(program.as_str(), "make" | "gmake" | "mingw32-make" | "nmake");
        if !make && program != "just" {
            return Vec::new();
        }
        let args: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
        let valued: &[&str] = if make { &["-C", "--directory", "-f", "--file", "--makefile", "-j", "-l", "-I", "-o", "-W"] } else { &["-f", "--justfile", "-d", "--working-directory", "--set", "--shell"] };
        let value = |names: &[&str]| args.windows(2).find(|p| names.contains(&p[0])).map(|p| p[1].to_string());
        let Some(base) = value(&["-C", "--directory", "-d", "--working-directory"]).map_or(here.map(Path::to_path_buf), |d| file(&d, r.dialect, here).map(|(p, _)| p)) else { return Vec::new() };
        let named = value(&["-f", "--file", "--makefile", "--justfile"]);
        let names: &[&str] = if make { &["GNUmakefile", "makefile", "Makefile"] } else { &["justfile", "Justfile", ".justfile"] };
        // `just` looks in the folders above, too.
        let dirs: Vec<&Path> = base.ancestors().take(if make { 1 } else { 6 }).collect();
        let Some(found) = named.map(|n| base.join(n)).or_else(|| dirs.iter().flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| self.there(p))) else { return Vec::new() };
        let Some(text) = self.text(&found, 0) else { return Vec::new() };
        let mut plain: Vec<String> = Vec::new();
        let mut i = 0;
        while let Some(a) = args.get(i) {
            i += if valued.contains(a) { 2 } else { 1 };
            if !a.starts_with('-') {
                plain.push(a.to_string());
            }
        }
        let dir = if make { base.clone() } else { found.parent().map(Path::to_path_buf).unwrap_or(base) };
        let list = if make { make_recipes(&text, &plain) } else { just_recipes(&text, &plain) };
        list.into_iter()
            .map(|(target, text)| {
                let how = told(&text).unwrap_or_else(|| How::Shell(recipe_shell(&found, self).unwrap_or(Dialect::Posix)));
                Piece { text, how, file: None, cwd: Some(dir.clone()), origin: Origin::Project, name: format!("{program} {target}"), args: Vec::new(), from: Some((found.clone(), None)) }
            })
            .collect()
    }
}

fn recipe_shell(found: &Path, u: &Unfold) -> Option<Dialect> {
    static SHELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*(?:SHELL\s*:?=|set\s+(?:windows-)?shell\s*:=)\s*(.*)$").expect("shell"));
    let text = u.text(found, 0)?;
    let set = SHELL.captures_iter(&text).last()?[1].to_lowercase();
    if set.contains("powershell") || set.contains("pwsh") {
        Some(Dialect::PowerShell)
    } else {
        set.contains("cmd").then_some(Dialect::Cmd)
    }
}

fn shell_of(ext: &str) -> Option<Dialect> {
    Some(match ext {
        "ps1" | "psm1" => Dialect::PowerShell,
        "bat" | "cmd" => Dialect::Cmd,
        "sh" | "bash" | "zsh" | "ksh" => Dialect::Posix,
        _ => return None,
    })
}

/// What the first line of a script says it is for: `#!/usr/bin/env python3`.
fn told(text: &str) -> Option<How> {
    let line = text.trim_start().strip_prefix("#!")?.lines().next()?.to_lowercase();
    let words: Vec<String> = line.split_whitespace().map(launchers::program).collect();
    words.iter().find_map(|w| match w.as_str() {
        "bash" | "sh" | "zsh" | "dash" | "ksh" => Some(How::Shell(Dialect::Posix)),
        "pwsh" | "powershell" => Some(How::Shell(Dialect::PowerShell)),
        w => Lang::of_program(w).map(How::Code),
    })
}

/// Code given with the command: `python -c "…"`, a heredoc for `node`.
fn inline(r: &Run, here: Option<&Path>) -> Option<Piece> {
    let name = launchers::program(&r.head.text);
    let args: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
    // awk 'BEGIN { system("git push") }'
    if matches!(name.as_str(), "awk" | "gawk" | "mawk") {
        let at = (0..args.len()).find(|i| !args[*i].starts_with('-') && !(*i > 0 && matches!(args[i - 1], "-F" | "-v" | "-f")))?;
        return args[at].contains("system").then(|| Piece { text: args[at].to_string(), how: How::Code(Lang::Other), file: None, cwd: here.map(Path::to_path_buf), origin: Origin::Typed, name: name.clone(), args: Vec::new(), from: None });
    }
    let how = How::Code(Lang::of_program(&name)?);
    let text = match script_at(&name, &r.args) {
        Some((k, true)) => r.args.get(k).map(|w| w.value().unwrap_or_else(|| w.text.clone()))?,
        None if launchers::module(&args).is_none() => r.stdin.clone()?,
        _ => return None,
    };
    Some(Piece { text, how, file: None, cwd: here.map(Path::to_path_buf), origin: Origin::Typed, name: name.clone(), args: Vec::new(), from: None })
}

/// The commands in a shell script that find the folder it lies in, replaced by
/// that folder.
fn in_its_folder(text: &str, script: &Path, dialect: Dialect) -> String {
    let Some(dir) = script.parent().map(|d| d.to_string_lossy().replace('\\', "/")) else { return text.to_string() };
    match dialect {
        Dialect::PowerShell => text.replace("$PSScriptRoot", &dir),
        Dialect::Cmd => text.replace("%~dp0", &format!("{dir}/")),
        Dialect::Posix => {
            static OWN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\$\(\s*dirname\s+(?:--\s+)?"?(?:\$0|\$\{0\}|\$\{BASH_SOURCE(?:\[0\])?(?::-\$0)?\}|\$BASH_SOURCE)"?\s*\)|\$\{(?:0|BASH_SOURCE(?:\[0\])?)%/\*\}"#).expect("own folder"));
            static STAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\$\(\s*(?:CDPATH=\s*)?cd\s+(?:--\s+)?"?([^"$()&;\s]+)"?\s*(?:>\s*/dev/null(?:\s+2>&1)?)?\s*&&\s*pwd(?:\s+-P)?\s*\)"#).expect("cd and pwd"));
            let one = OWN.replace_all(text, regex::NoExpand(&dir));
            STAND.replace_all(&one, "$1").into_owned()
        }
    }
}

/// `$1`, `${2:-x}`, `%1` of a script with what it was given.
fn given(text: &str, args: &[String], dialect: Dialect) -> String {
    let simple = |a: &String| !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "_./\\:-*".contains(c));
    let mut out = text.to_string();
    for (i, a) in args.iter().take(9).enumerate().filter(|(_, a)| simple(a)) {
        let n = i + 1;
        out = match dialect {
            Dialect::Cmd => out.replace(&format!("%~{n}"), a).replace(&format!("%{n}"), a),
            Dialect::Posix => {
                static ONE: LazyLock<Vec<Regex>> = LazyLock::new(|| (1..=9).map(|n| Regex::new(&format!(r"\$\{{{n}(?::?-[^}}]*)?\}}|\${n}")).expect("argument")).collect());
                ONE[i].replace_all(&out, regex::NoExpand(a)).into_owned()
            }
            Dialect::PowerShell => out.replace(&format!("$args[{i}]"), a),
        };
    }
    if dialect == Dialect::Posix {
        static OR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{[1-9]:?-([^}$]*)\}").expect("default"));
        out = OR.replace_all(&out, "$1").into_owned();
        if args.iter().all(simple) && !args.is_empty() {
            out = out.replace("\"$@\"", &args.join(" ")).replace("$@", &args.join(" ")).replace("$*", &args.join(" "));
        }
    }
    out
}

// ------------------------------------------------------------ package.json

/// npm gives its scripts to cmd.exe; most are written for any shell.
fn shell_of_scripts(text: &str) -> Dialect {
    static CMD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:if\s+(?:not\s+)?exist|(?:rd|rmdir|del|copy|xcopy|move)\s+/[a-z])\b|%\w+%").expect("cmd"));
    if CMD.is_match(text) { Dialect::Cmd } else { Dialect::Posix }
}

/// A script of a package.json.
pub(super) struct Script {
    /// With what is given to it behind its name.
    pub text: String,
    /// As it stands there.
    stands: String,
    /// Where it runs.
    pub dir: PathBuf,
    /// What to call it: `npm run build`.
    name: String,
}

/// `nx run web:format`, `nx format web`, `nx run-many -t lint format`: which
/// targets, and of which project.
fn nx_targets<'a>(args: &[&'a str]) -> (Vec<&'a str>, Option<&'a str>) {
    let (mut names, mut which, mut words): (Vec<&str>, Option<&str>, Vec<&str>) = Default::default();
    let mut i = 0;
    while let Some(a) = args.get(i).copied() {
        i += 1;
        let (n, v) = a.split_once('=').map_or((a, None), |(n, v)| (n, Some(v)));
        match n {
            "-t" | "--target" | "--targets" => match v {
                Some(v) => names.extend(v.split(',')),
                None => {
                    while let Some(x) = args.get(i).filter(|x| !x.starts_with('-')) {
                        names.extend(x.split(','));
                        i += 1;
                    }
                }
            },
            "-p" | "--project" | "--projects" => {
                which = v.or_else(|| args.get(i).copied());
                i += usize::from(v.is_none());
            }
            _ if a.starts_with('-') => {}
            _ => words.push(a),
        }
    }
    match words[..] {
        ["run", it, ..] => {
            let mut parts = it.split(':');
            which = parts.next().or(which);
            names.extend(parts.next());
        }
        ["run-many" | "affected" | "graph" | "reset" | "migrate" | "sync" | "daemon" | "show" | "list" | "report", ..] => {}
        [target, ref project @ ..] => {
            names.push(target);
            which = project.first().copied().or(which);
        }
        _ => {}
    }
    (names, which)
}

/// What a package manager runs of package.json.
pub(super) fn package_scripts(r: &Run, here: Option<&Path>) -> Vec<Script> {
    let mut program = launchers::program(&r.head.text);
    let all = matches!(program.as_str(), "run-s" | "run-p" | "npm-run-all" | "npm-run-all2");
    // `turbo run lint`: the script of that name in every package.
    let nx = program == "nx";
    let spread = nx || matches!(program.as_str(), "turbo" | "lerna");
    if spread {
        program = "pnpm".into();
    }
    if !all && !matches!(program.as_str(), "npm" | "pnpm" | "yarn" | "bun" | "node") {
        return Vec::new();
    }
    let Some(here) = here else { return Vec::new() };
    let mut args: Vec<&str> = r.args.iter().map(|w| w.text.as_str()).collect();
    if nx {
        let (names, project) = nx_targets(&args);
        args = project.iter().flat_map(|p| ["--filter", *p]).chain(["run"]).chain(names).collect();
    }
    const DIRS: &[&str] = &["--prefix", "-C", "--dir", "--cwd"];
    const WHICH: &[&str] = &["--filter", "-F", "--workspace", "-w"];
    const VALUED: &[&str] = &["--prefix", "-C", "--dir", "--cwd", "--filter", "-F", "--workspace", "--loglevel", "--reporter", "--registry", "--cache"];
    // pnpm's `-w` is the root and takes no value.
    let valued = |a: &str| VALUED.contains(&a) || a == "-w" && program == "npm";
    let mut dir = here.to_path_buf();
    let mut which: Option<String> = None;
    let mut words: Vec<&str> = Vec::new();
    let mut rest: Vec<&str> = Vec::new();
    let mut everywhere = spread;
    let mut i = 0;
    while let Some(a) = args.get(i).copied() {
        i += 1;
        let (n, v) = a.split_once('=').map_or((a, None), |(n, v)| (n, Some(v)));
        if a == "--" {
            rest = args[i..].to_vec();
            break;
        }
        if a.starts_with('-') && words.len() < 2 || a.starts_with('-') && program == "npm" {
            let value = v.or_else(|| if valued(n) { args.get(i).copied() } else { None });
            i += usize::from(v.is_none() && valued(n));
            if DIRS.contains(&n) {
                dir = value.and_then(|d| file(d, r.dialect, Some(here))).map_or(dir, |(d, _)| d);
            } else if WHICH.contains(&n) {
                which = value.map(str::to_string).or(which);
            } else if matches!(n, "-r" | "--recursive" | "--workspaces" | "-ws") {
                everywhere = true;
            } else if n == "--run" && program == "node" {
                words = vec!["run"];
                words.extend(args.get(i));
                i += 1;
            }
            continue;
        }
        words.push(a);
        // yarn, pnpm and bun hand on what stands behind the name.
        if program != "npm" && !all && (words.len() == 2 && matches!(words[0], "run" | "run-script") || words.len() == 1 && !matches!(a, "run" | "run-script" | "workspace")) {
            rest = args[i..].iter().filter(|a| **a != "--").copied().collect();
            break;
        }
    }
    // `turbo run lint format --filter=web`: they come behind each other.
    let mut tasks: Vec<&str> = Vec::new();
    if spread {
        let mut k = 0;
        while let Some(a) = rest.get(k).copied() {
            k += 1;
            match a.split_once('=') {
                Some((n, v)) if WHICH.contains(&n) => which = Some(v.to_string()),
                None if WHICH.contains(&a) => {
                    which = rest.get(k).map(|v| v.to_string());
                    k += 1;
                }
                _ if a.starts_with('-') => {}
                _ => tasks.push(a),
            }
        }
        rest.clear();
    }
    // `yarn workspaces run format`, `yarn workspaces foreach -A run format`
    if words.first() == Some(&"workspaces") {
        let all: Vec<&str> = words.iter().copied().chain(rest.iter().copied()).collect();
        if let Some(k) = all.iter().position(|w| *w == "run") {
            (words, rest) = (all[k..].iter().copied().take(2).collect(), all[k..].iter().copied().skip(2).collect());
            everywhere = true;
        }
    }
    if words.first() == Some(&"workspace") && words.len() > 1 {
        which = Some(words[1].to_string());
        words.drain(..2);
        if words.first() != Some(&"run") {
            words.insert(0, "run");
        }
    }
    let names: Vec<&str> = match &words[..] {
        _ if all => words.clone(),
        ["run" | "run-script" | "rum" | "urn", n, ..] => vec![n],
        _ if program == "node" => return Vec::new(),
        ["t" | "tst", ..] => vec!["test"],
        ["i" | "add" | "ci", ..] => vec!["install", "prepare"],
        ["install", ..] => vec!["install", "prepare"],
        [n, ..] => vec![n],
        _ => return Vec::new(),
    };
    let names: Vec<&str> = names.into_iter().chain(tasks).collect();
    // (One package alone may be run that way, too.)
    let dirs = match (everywhere || which.is_some(), which.as_deref()) {
        (false, _) => vec![dir],
        (true, w) => Some(members(&dir, w)).filter(|m| !m.is_empty()).or_else(|| Some(members(&dir, None)).filter(|m| spread && !m.is_empty())).unwrap_or_else(|| vec![dir]),
    };
    let mut out = Vec::new();
    for d in dirs {
        let Some(root) = d.ancestors().take(6).find(|p| p.join("package.json").is_file()).map(Path::to_path_buf) else { continue };
        let Some(v) = package_json(&root) else { continue };
        let Some(scripts) = v["scripts"].as_object() else { continue };
        for n in &names {
            for s in scripts.keys().filter(|s| *s == n || all && fits(s, n)) {
                for k in [format!("pre{s}"), s.clone(), format!("post{s}")] {
                    let Some(text) = scripts.get(&k).and_then(|t| t.as_str()) else { continue };
                    let more = if k == *s && !rest.is_empty() { format!(" {}", rest.iter().map(|a| if a.contains(' ') { format!("'{a}'") } else { a.to_string() }).collect::<Vec<_>>().join(" ")) } else { String::new() };
                    out.push(Script { text: format!("{text}{more}"), stands: text.to_string(), dir: root.clone(), name: format!("{} run {k}", if all { "npm" } else { &program }) });
                }
            }
            // `npm install` runs `postinstall` also without an `install`.
            if !scripts.contains_key(*n) && *n == "install" {
                out.extend(["preinstall", "postinstall"].iter().filter_map(|k| scripts.get(*k).and_then(|t| t.as_str()).map(|t| Script { text: t.to_string(), stands: t.to_string(), dir: root.clone(), name: format!("{program} {k}") })));
            }
        }
    }
    out
}

/// The packages of a workspace, or the one called `which`.
fn members(root: &Path, which: Option<&str>) -> Vec<PathBuf> {
    if let Some(p) = which.map(|w| root.join(w.trim_start_matches("./").trim_end_matches("..."))).filter(|p| p.join("package.json").is_file()) {
        return vec![p];
    }
    let mut globs: Vec<String> = package_json(root).map(|v| {
        let list = if v["workspaces"].is_array() { v["workspaces"].clone() } else { v["workspaces"]["packages"].clone() };
        list.as_array().into_iter().flatten().filter_map(|g| g.as_str().map(str::to_string)).collect()
    }).unwrap_or_default();
    if let Ok(t) = std::fs::read_to_string(root.join("pnpm-workspace.yaml")) {
        globs.extend(t.lines().filter_map(|l| l.trim().strip_prefix("- ")).map(|g| g.trim().trim_matches(['"', '\'']).to_string()));
    }
    let found = globs.iter().filter(|g| !g.starts_with('!')).flat_map(|g| there(&root.join(g), false, false)).filter(|p| p.join("package.json").is_file()).take(40);
    // (`ui` is what `@shop/ui` goes by.)
    let called = |n: &str, w: &str| fits(n, w) || n.rsplit('/').next().is_some_and(|l| fits(l, w));
    found.filter(|p| which.is_none_or(|w| package_json(p).is_some_and(|v| v["name"].as_str().is_some_and(|n| called(n, w))))).collect()
}

// ------------------------------------------------------------------ recipes

/// Lines that go on in the next one, as one. Those of a recipe, which begin
/// with one of `indent`, are a shell's: it puts nothing in the place of the line
/// break, and `git pu\` + `sh` is a push. Elsewhere it counts as a blank.
fn joined(text: &str, indent: &[char]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut goes_on = false;
    for l in text.lines() {
        let l = l.trim_end_matches('\r');
        // (Two of them are one that is meant as such.)
        let more = l.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1;
        let l = l.strip_suffix('\\').filter(|_| more).unwrap_or(l);
        match out.last_mut() {
            // make takes one tab from the next line, just all of its blanks.
            Some(last) if goes_on && last.starts_with(indent) => last.push_str(if indent == ['\t'] { l.strip_prefix('\t').unwrap_or(l) } else { l.trim_start() }),
            Some(last) if goes_on => {
                last.push(' ');
                last.push_str(l.trim_start());
            }
            _ => out.push(l.to_string()),
        }
        goes_on = more;
    }
    out
}

/// The recipes `make goals` runs, those of what they need first.
fn make_recipes(text: &str, goals: &[String]) -> Vec<(String, String)> {
    static SET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:export\s+|override\s+)*([A-Za-z_][\w.-]*)\s*(\?|\+|!|:{1,3})?=\s*(.*)$").expect("variable"));
    struct Rule {
        targets: Vec<String>,
        needs: Vec<String>,
        lines: Vec<String>,
    }
    let mut vars: HashMap<String, String> = HashMap::from([("MAKE".to_string(), "make".to_string()), ("RM".to_string(), "rm -f".to_string()), ("CURDIR".to_string(), ".".to_string())]);
    let mut rules: Vec<Rule> = Vec::new();
    // So many variables are put in, all in all.
    let left = Cell::new(20_000);
    for l in joined(text, &['\t']) {
        if let Some(cmd) = l.strip_prefix('\t') {
            if let Some(r) = rules.last_mut() {
                r.lines.push(cmd.to_string());
            }
            continue;
        }
        let l = l.split(" #").next().unwrap_or("").to_string();
        if l.trim().is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(c) = SET.captures(&l) {
            let (n, v) = (c[1].to_string(), c[3].trim().to_string());
            match c.get(2).map(|m| m.as_str()) {
                Some("?") if vars.contains_key(&n) => {}
                Some("+") => {
                    let old = vars.entry(n).or_default();
                    *old = format!("{old} {v}");
                }
                _ => _ = vars.insert(n, v),
            }
            continue;
        }
        let Some((t, n)) = l.split_once(':') else { continue };
        let (n, cmd) = n.split_once(';').map_or((n, None), |(n, c)| (n, Some(c.trim().to_string())));
        rules.push(Rule { targets: t.split_whitespace().map(|t| fill(t, &vars, "", &[], 0, &left)).collect(), needs: fill(n.trim_start_matches(':'), &vars, "", &[], 0, &left).split_whitespace().map(str::to_string).collect(), lines: cmd.into_iter().collect() });
    }
    // make NAME=value goal
    let (sets, goals): (Vec<&String>, Vec<&String>) = goals.iter().partition(|g| launchers::is_assignment(g));
    vars.extend(sets.iter().filter_map(|s| s.split_once('=').map(|(n, v)| (n.to_string(), v.to_string()))));
    let first = rules.iter().flat_map(|r| &r.targets).find(|t| !t.starts_with('.') && !t.contains('%')).cloned();
    let mut todo: Vec<String> = if goals.is_empty() { first.into_iter().collect() } else { goals.into_iter().rev().cloned().collect() };
    let mut done: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    while let Some(goal) = todo.pop() {
        if !done.insert(goal.clone()) || done.len() > MOST {
            continue;
        }
        for r in rules.iter().filter(|r| r.targets.contains(&goal)) {
            todo.extend(r.needs.iter().rev().cloned());
            // Each line gets a shell of its own.
            let lines: Vec<String> = r.lines.iter().map(|l| format!("({}\n)", fill(l.trim_start_matches(['@', '-', '+', ' ']), &vars, &goal, &r.needs, 0, &left))).collect();
            if !lines.is_empty() {
                out.push((goal.clone(), lines.join("\n")));
            }
        }
    }
    out
}

/// `$(NAME)`, `${NAME}`, `$@`, `$<`, `$^`, `$$` of a Makefile.
fn fill(text: &str, vars: &HashMap<String, String>, goal: &str, needs: &[String], depth: usize, left: &Cell<usize>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while let Some(c) = chars.get(i) {
        i += 1;
        if *c != '$' {
            out.push(*c);
            continue;
        }
        let Some(n) = chars.get(i) else { break };
        i += 1;
        match n {
            '$' => out.push('$'),
            '@' => out.push_str(goal),
            '<' => out.push_str(needs.first().map_or("", String::as_str)),
            '^' | '+' => out.push_str(&needs.join(" ")),
            '(' | '{' => {
                let close = if *n == '(' { ')' } else { '}' };
                let mut depth_in = 1;
                let from = i;
                while let Some(c) = chars.get(i) {
                    depth_in += i32::from(c == n) - i32::from(*c == close);
                    if depth_in == 0 {
                        break;
                    }
                    i += 1;
                }
                let name: String = chars[from..i.min(chars.len())].iter().collect();
                i += 1;
                match vars.get(name.trim()) {
                    Some(v) if depth < 8 && left.get() > 0 => {
                        left.set(left.get() - 1);
                        out.push_str(&fill(v, vars, goal, needs, depth + 1, left));
                    }
                    // $(shell …), $(wildcard …): not worked out.
                    _ if name.contains(' ') => out.push_str("$()"),
                    _ => {}
                }
            }
            n => out.push_str(vars.get(&n.to_string()).map_or("", String::as_str)),
        }
    }
    out
}

/// The recipes `just goals` runs, those of what they need first.
fn just_recipes(text: &str, given: &[String]) -> Vec<(String, String)> {
    struct Recipe {
        name: String,
        params: Vec<(String, Option<String>)>,
        needs: Vec<String>,
        lines: Vec<String>,
    }
    let bare = |v: &str| v.trim().trim_matches(['"', '\'', '`']).to_string();
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut alias: HashMap<String, String> = HashMap::new();
    let mut list: Vec<Recipe> = Vec::new();
    for l in joined(text, &[' ', '\t']) {
        if l.starts_with([' ', '\t']) {
            if let Some(r) = list.last_mut().filter(|_| !l.trim().is_empty()) {
                r.lines.push(l.trim_start().to_string());
            }
            continue;
        }
        if l.trim().is_empty() || l.starts_with(['#', '[']) || l.starts_with("set ") || l.starts_with("import") || l.starts_with("mod ") {
            continue;
        }
        if let Some((n, v)) = l.split_once(":=") {
            match n.trim().strip_prefix("alias ") {
                Some(a) => _ = alias.insert(a.trim().to_string(), v.trim().to_string()),
                None => _ = vars.insert(n.trim().trim_start_matches("export ").trim().to_string(), bare(v)),
            }
            continue;
        }
        let Some((head, needs)) = l.split_once(':') else { continue };
        let mut words = head.trim_start_matches('@').split_whitespace();
        let Some(name) = words.next().map(str::to_string) else { continue };
        let params = words.map(|w| w.trim_start_matches(['+', '*', '$'])).map(|w| w.split_once('=').map_or((w.to_string(), None), |(n, d)| (n.to_string(), Some(bare(d))))).collect();
        list.push(Recipe { name, params, needs: needs.split_whitespace().map(|n| n.trim_matches(['(', ')', '&']).to_string()).filter(|n| !n.is_empty()).collect(), lines: Vec::new() });
    }
    let goal = given.iter().find(|g| !g.contains('=')).map(|g| alias.get(g).unwrap_or(g).clone()).or_else(|| list.iter().find(|r| r.name == "default").or(list.first()).map(|r| r.name.clone()));
    let args: Vec<String> = given.iter().skip_while(|g| g.contains('=')).skip(1).cloned().collect();
    let mut todo: Vec<(String, Vec<String>)> = goal.map(|g| (g, args)).into_iter().collect();
    let mut done: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    while let Some((goal, args)) = todo.pop() {
        let Some(r) = list.iter().find(|r| r.name == goal).filter(|_| done.insert(goal.clone()) && done.len() < MOST) else { continue };
        todo.extend(r.needs.iter().filter(|n| *n != "&&").map(|n| (n.clone(), Vec::new())));
        let values: HashMap<&str, String> = r.params.iter().enumerate().filter_map(|(i, (n, d))| args.get(i).cloned().or(d.clone()).map(|v| (n.as_str(), v))).collect();
        let put = |l: &String| {
            static HOLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{\s*([^}]*?)\s*\}\}").expect("hole"));
            HOLE.replace_all(l, |c: &regex::Captures| values.get(&c[1]).or(vars.get(&c[1])).cloned().unwrap_or_else(|| if c[1].starts_with(['"', '\'']) { bare(&c[1]) } else { "$()".into() })).into_owned()
        };
        let own = r.lines.first().is_some_and(|l| l.starts_with("#!"));
        let lines: Vec<String> = r.lines.iter().map(put).map(|l| if own { l } else { format!("({}\n)", l.trim_start_matches(['@', '-'])) }).collect();
        if !lines.is_empty() {
            out.push((goal, lines.join("\n")));
        }
    }
    out
}

/// The script a shell or an interpreter is given, as a command of its own:
/// `bash deploy.sh x` is `deploy.sh x`.
pub(super) fn as_command(r: &Run) -> Option<Run> {
    let name = launchers::program(&r.head.text);
    let at = if matches!(name.as_str(), "source" | ".") {
        0
    } else if INTERPRETERS.contains(&name.as_str()) {
        script_at(&name, &r.args).filter(|(_, code)| !code)?.0
    } else {
        let w = script_of_shell(&name, &r.args).filter(|_| matches!(name.as_str(), "powershell" | "pwsh" | "cmd" | "bash" | "sh" | "zsh" | "dash" | "ash" | "ksh"))?;
        r.args.iter().position(|x| std::ptr::eq(x, w))?
    };
    let head = r.args.get(at)?.clone();
    Some(Run { program: program_name(&head.text), head, args: r.args[at + 1..].to_vec(), dynamic: false, ..r.clone() })
}

/// What a package manager runs of package.json, as command lines.
pub(super) fn package_lines(r: &Run, here: Option<&Path>) -> Vec<String> {
    package_scripts(r, here).into_iter().map(|s| s.text).collect()
}

/// What a program is given to run together with its command: code behind `-c`,
/// the words behind a launcher. For checks that look for words in it.
pub(super) fn handed_on(r: &Run) -> Option<String> {
    let words: Vec<&str> = std::iter::once(&r.head).chain(&r.args).map(|w| w.text.as_str()).collect();
    let name = launchers::program(words[0]);
    let code = INTERPRETERS.contains(&name.as_str()) && script_at(&name, &r.args).is_some_and(|(_, code)| code);
    (code || launchers::start(&words).is_some()).then(|| words[1..].join(" "))
}

/// The scripts and recipes `runs` start, with the shell they are for; `None`:
/// another language.
pub(super) fn scripts_of(runs: &[Run], here: Option<&Path>) -> Vec<(String, Option<Dialect>)> {
    let u = Unfold { commands: Vec::new(), programs: Vec::new(), seen: HashSet::new(), put: HashMap::new() };
    let of = |r: &Run| {
        let here = r.cwd.as_deref().or(here);
        u.from_files(r, here).into_iter().chain(u.recipes(r, here))
    };
    runs.iter().flat_map(of).map(|p| (p.text, if let How::Shell(d) = p.how { Some(d) } else { None })).collect()
}

/// The words of a run as one line, for a refusal.
pub(super) fn line_of(r: &Run) -> String {
    let word = |w: &Word| if w.text.contains(' ') { format!("\"{}\"", w.text) } else { w.text.clone() };
    std::iter::once(&r.head).chain(&r.args).map(word).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipes_are_read() {
        let mk = "OUT ?= dist\nCLEAN = rm -rf $(OUT)\n.PHONY: all push\nall: build\n\nbuild: ## builds\n\t@npm run build\n\npush: build check\n\tgit push \\\n\t  origin main\n\t-$(CLEAN)\n\tcd web && npm i\ncheck: ; npm test\n%.o: %.c\n\tcc $<\n";
        let r = make_recipes(mk, &["push".into()]);
        assert_eq!(r.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["push", "build", "check"]);
        assert!(r[0].1.contains("(git push   origin main\n)") && r[0].1.contains("(rm -rf dist\n)") && r[2].1.contains("npm test"), "{r:?}");
        assert_eq!(make_recipes(mk, &[]).iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["build"], "the first target and what it needs");
        assert!(make_recipes(mk, &["push".into(), "OUT=x".into()])[0].1.contains("rm -rf x"));
        // One that swells with every step is read no further than that.
        let swells: String = (0..8).map(|i| format!("A{i} = {}\n", format!("$(A{})", i + 1).repeat(40))).collect();
        assert_eq!(make_recipes(&format!("{swells}A8 =\nall:\n\techo $(A0)\n"), &[]).len(), 1);
        let j = "set shell := [\"bash\", \"-c\"]\nname := \"main\"\nalias p := push\n\n# comment\npush branch=name: build\n    git push origin {{branch}}\n    @echo {{name}}\n\nbuild:\n    npm run build\n\nport target:\n    #!/usr/bin/env python3\n    import os\n    os.system('git push')\n";
        let r = just_recipes(j, &["p".into(), "work".into()]);
        assert!(r[0].1.contains("(git push origin work\n)") && r[0].1.contains("(echo main\n)") && r[1].0 == "build", "{r:?}");
        assert!(matches!(told(&just_recipes(j, &["port".into()])[0].1), Some(How::Code(Lang::Python))));
        // A word goes on behind the line break, but not behind two backslashes.
        assert_eq!(make_recipes("A = 1 \\\n  2\nall:\n\tgit pu\\\n\tsh $(A)\n\techo a\\\\\n\tgit push\n", &[])[0].1, "(git push 1  2\n)\n(echo a\\\\\n)\n(git push\n)");
        assert_eq!(just_recipes("all:\n    git pu\\\n      sh\n", &[])[0].1, "(git push\n)");
    }

    #[test]
    fn a_script_knows_its_folder_and_what_it_was_given() {
        let f = Path::new(r"C:\p\tools\a.sh");
        for t in ["cd \"$(dirname \"$0\")\"", "cd $(dirname ${BASH_SOURCE[0]})", "cd \"${BASH_SOURCE[0]%/*}\""] {
            assert_eq!(in_its_folder(t, f, Dialect::Posix).replace('"', ""), "cd C:/p/tools", "{t}");
        }
        assert_eq!(in_its_folder("D=\"$( cd \"$( dirname \"${BASH_SOURCE[0]}\" )/..\" >/dev/null 2>&1 && pwd )\"", f, Dialect::Posix), "D=\"C:/p/tools/..\"");
        assert_eq!(given("rm -rf \"$1\" ${2:-x} $10 \"$@\"", &["data".into()], Dialect::Posix), "rm -rf \"data\" x data0 data");
        assert_eq!(given("del %1 %~2", &["a.txt".into(), "b".into()], Dialect::Cmd), "del a.txt b");
    }

    #[test]
    fn what_is_handed_on() {
        let runs = |c: &str| crate::coding::command_risk::runs(c, Dialect::Posix, None);
        let handed = |c: &str| runs(c).iter().find_map(handed_on);
        assert_eq!((handed("python -c 'a()'").as_deref(), handed("sudo git commit").as_deref()), (Some("-c a()"), Some("git commit")));
        assert!(handed("python a.py").is_none() && handed("git commit -m x").is_none());
        let top = std::env::temp_dir().join(format!("puni-scripts-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&top).unwrap();
        std::fs::write(top.join("a.sh"), "git commit\n").unwrap();
        std::fs::write(top.join("b.py"), "print(1)\n").unwrap();
        let of = |c: &str| scripts_of(&runs(c), Some(&top));
        assert_eq!((of("bash a.sh"), of("./a"), of("python b.py")), (vec![("git commit\n".to_string(), Some(Dialect::Posix))], vec![("git commit\n".to_string(), Some(Dialect::Posix))], vec![("print(1)\n".to_string(), None)]));
        std::fs::remove_dir_all(top).unwrap();
    }
}
