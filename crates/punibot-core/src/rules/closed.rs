//! Files the owner's rules keep closed to reading (`Cấm đọc: .env, KeToan/**`).
//!
//! Three things hold them closed. A call that opens one by its name does not
//! run ([`reads`], asked by `actions::find`). A search leaves them out by
//! itself and says how many there were: never whether they would have matched,
//! which would give a secret away letter by letter. And whatever prints goes
//! through a net (`blanks.rs`), which takes out what stands in them. Programs may
//! use the files all the same: `docker compose --env-file .env up`, `source
//! .env && npm start`.
//!
//! A file the owner wants to be asked about first is closed in the same way
//! until he has allowed it in this turn or ordered it himself ([`Asks`]).
//!
//! In a chat several people read, what PUNI keeps about its owner is closed like
//! that as well, whatever the rules say ([`Closed::memory`]).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use super::actions::{git_words, may_be, Call, ToRead};
use super::line::INTERPRETERS;
use super::scripts::handed_on;
use super::text::tones;
use super::{real_path, Check, Rule};
use crate::coding::command_files::{effects, Effect, Role};
use crate::coding::command_risk::{self, Dialect, Run, Word};
use crate::state::WorkspaceScope;
use crate::workspaces::{composed, native_path, path_is_within};

pub use super::blanks::withheld;
pub(crate) use super::blanks::{prints, unquoted};

/// Closed files that are looked for at most.
const MOST_FILES: usize = 200;
/// Entries of folders passed on the way, and the time for it.
const MOST_ENTRIES: usize = 40_000;
const MOST_TIME: Duration = Duration::from_millis(1_500);

// ---------------------------------------------------------------- patterns

#[derive(Debug, Clone)]
enum Shape {
    /// The file or folder of this name, and what lies in it.
    Named(String),
    Glob(Regex),
}

#[derive(Debug, Clone)]
struct Pattern {
    /// As the owner wrote it.
    text: String,
    shape: Option<Shape>,
    /// He wants to be asked first.
    asks: Option<Asks>,
    /// No rule: PUNI's memory of its owner ([`Closed::memory`]).
    own: bool,
}

/// What is open of the files the owner wants to be asked about.
#[derive(Debug, Clone)]
struct Asks {
    allowed: Allowed,
    ordered: Option<ToRead>,
}

/// What he has allowed in this turn: a file, a folder, or all that a pattern
/// speaks of. One memory for all copies of the turn's rules.
#[derive(Debug, Clone, Default)]
pub(super) struct Allowed(Arc<Mutex<Vec<Pattern>>>);

impl Allowed {
    fn list(&self) -> MutexGuard<'_, Vec<Pattern>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.list().is_empty()
    }

    /// `what`: a path made [`plain`], or a pattern.
    pub(super) fn add(&self, what: &str) {
        let mut list = self.list();
        if !list.iter().any(|p| p.text == what) {
            list.push(Pattern::new(what));
        }
    }

    pub(super) fn has(&self, what: &str) -> bool {
        self.list().iter().any(|p| p.text == what || p.holds(what))
    }
}

impl Asks {
    /// Whether `file` is open; `path`: it made [`plain`].
    fn opens(&self, pattern: &str, file: &Path, path: &str) -> bool {
        self.ordered.as_ref().is_some_and(|o| o.names(file, pattern)) || self.allowed.has(path) || !self.allowed.is_empty() && self.allowed.has(&plain(&real_path(file)))
    }

    /// Whether anything may be.
    fn opens_some(&self) -> bool {
        self.ordered.is_some() || !self.allowed.is_empty()
    }
}

/// A path as patterns are compared with: forward slashes, lower case.
pub(super) fn plain(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let raw = match raw.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => crate::workspaces::clean_win_path_str(&raw),
    };
    raw.replace('\\', "/").to_lowercase()
}

/// `file` as it is seen from `root`, however the two are spelled; the whole
/// path when it lies elsewhere.
fn below(file: &Path, root: &Path) -> String {
    let (f, r) = (plain(file), plain(root));
    f.strip_prefix(r.trim_end_matches('/')).and_then(|t| t.strip_prefix('/')).map(str::to_string).unwrap_or(f)
}

fn is_absolute(p: &str) -> bool {
    p.starts_with('/') || p.as_bytes().get(1) == Some(&b':')
}

/// The pattern without what only says "and everything in it".
pub(super) fn stem(pattern: &str) -> (String, bool) {
    let mut p = super::reach::spelled_out(pattern).replace('\\', "/");
    let mut below = false;
    while p.ends_with("/**") || p.ends_with("/*") || p.ends_with('/') {
        p = p.trim_end_matches("/**").trim_end_matches("/*").trim_end_matches('/').to_string();
        below = true;
    }
    (p.trim_start_matches("./").to_string(), below)
}

impl Pattern {
    /// Reads it as `actions::path_matches` does, once for many files.
    fn new(text: &str) -> Self {
        let (p, below) = stem(text);
        let p = tones(&composed(&p).to_lowercase(), true).into_owned();
        let shape = if p.is_empty() {
            None
        } else if !p.contains(['*', '?']) {
            Some(Shape::Named(p))
        } else {
            let start = if is_absolute(&p) { "^" } else { "(^|/)" };
            let body = super::reach::expression(&p);
            Regex::new(&format!("{start}{body}{}$", if below { "(/.*)?" } else { "" })).ok().map(Shape::Glob)
        };
        Self { text: text.trim().to_string(), shape, asks: None, own: false }
    }

    /// Whether it speaks of this file and keeps it closed now.
    fn closes(&self, file: &Path, path: &str) -> bool {
        self.holds(path) && !self.asks.as_ref().is_some_and(|a| a.opens(&self.text, file, path))
    }

    fn holds(&self, path: &str) -> bool {
        let path = &*tones(&composed(path), true).into_owned();
        match &self.shape {
            None => false,
            Some(Shape::Glob(r)) => r.is_match(path),
            Some(Shape::Named(n)) if is_absolute(n) => path == n || path.strip_prefix(n.as_str()).is_some_and(|r| r.starts_with('/')),
            Some(Shape::Named(n)) => path.match_indices(n.as_str()).any(|(i, _)| (i == 0 || path.as_bytes()[i - 1] == b'/') && matches!(path.as_bytes().get(i + n.len()), None | Some(b'/'))),
        }
    }

    /// The pattern for programs with globs of their own, seen from `root`
    /// (`**/.env`). `*` crosses folders in the owner's patterns: there it needs
    /// a `**` beside it. `None`: it speaks of files elsewhere.
    /// (Git and ripgrep tell "Hoá đơn" from "Hóa đơn": both are named.)
    fn globs(&self, root: &Path) -> Vec<String> {
        let (p, _) = stem(&self.text);
        let mut out: Vec<String> = Vec::new();
        for p in [p.clone(), tones(&p, true).into_owned(), tones(&p, false).into_owned()] {
            out.extend(Self::glob(&p, root).filter(|g| !out.contains(g)));
        }
        out
    }

    fn glob(p: &str, root: &Path) -> Option<String> {
        let p = if is_absolute(p) {
            let front = format!("{}/", plain(root).trim_end_matches('/'));
            p.to_lowercase().starts_with(&front).then(|| p.chars().skip(front.chars().count()).collect::<String>())?
        } else {
            format!("**/{p}")
        };
        let mut out: Vec<&str> = Vec::new();
        for part in p.split('/') {
            let last = out.last().copied();
            if part != "**" && last.is_some_and(|l| l != "**" && (part.contains('*') || l.contains('*'))) {
                out.push("**");
            }
            out.push(part);
        }
        (!p.is_empty()).then(|| out.join("/"))
    }

    /// It names something in a folder that only builds fill (`dist/keys.json`):
    /// the owner means that very file.
    fn names_in(&self, folder: &str) -> bool {
        let (p, _) = stem(&self.text);
        p.rsplit_once('/').is_some_and(|(front, _)| front.split('/').any(|f| f.eq_ignore_ascii_case(folder)))
    }
}

/// The closed files of a chat.
#[derive(Debug, Clone)]
pub struct Closed {
    patterns: Vec<Pattern>,
}

/// What a search says about files it left out.
pub fn left_out(n: usize) -> String {
    if n == 1 { "(1 file the owner's rules keep closed was left out)".into() } else { format!("({n} files the owner's rules keep closed were left out)") }
}

/// Whether a result says so.
pub(super) fn tells_of_some(output: &str) -> bool {
    output.contains("the owner's rules keep")
}

impl Closed {
    /// `None` when no rule closes a file.
    pub fn of(rules: &[Rule]) -> Option<Arc<Closed>> {
        let mut patterns: Vec<Pattern> = Vec::new();
        for r in rules {
            for it in r.items() {
                let (p, first) = match &it.check {
                    Check::Read(p) => (p, false),
                    Check::Ask(what) => match &**what {
                        Check::Read(p) => (p, true),
                        _ => continue,
                    },
                    _ => continue,
                };
                let asks = first.then(|| Asks { allowed: r.heard.allowed.clone(), ordered: ToRead::of(&r.heard.words) });
                match patterns.iter().position(|x| x.text == p.trim()) {
                    // (What another rule keeps closed for good no yes opens.)
                    Some(i) if asks.is_none() => patterns[i].asks = None,
                    Some(_) => {}
                    None => patterns.push(Pattern { asks, ..Pattern::new(p) }),
                }
            }
        }
        (!patterns.is_empty()).then(|| Arc::new(Closed { patterns }))
    }

    /// What PUNI keeps about its owner in its own folder, for a chat several people
    /// read. By the whole path: a project's own `memory/` is no secret.
    pub(super) fn memory(workspace: &Path) -> Closed {
        let mut patterns: Vec<Pattern> = Vec::new();
        for path in ["USER.md", "memory", "plans"].map(|n| workspace.join(n)) {
            // (Behind a link the tools see where it leads.)
            for text in [plain(&path), plain(&real_path(&path))] {
                if !patterns.iter().any(|p| p.text == text) {
                    patterns.push(Pattern { own: true, ..Pattern::new(&text) });
                }
            }
        }
        Closed { patterns }
    }

    /// The files whose words are looked for in what is printed in `folder`: all that the
    /// rules close, and of the memory what PUNI keeps in words about its owner. (Plans and
    /// notes quote commands and code, which stand in honest files as well.)
    pub(super) fn told_in(&self, folder: &Path) -> Vec<PathBuf> {
        let (own, rules): (Vec<Pattern>, Vec<Pattern>) = self.patterns.iter().cloned().partition(|p| p.own);
        let mut out = if rules.is_empty() { Vec::new() } else { Closed { patterns: rules }.files(folder).to_vec() };
        let memory = own.iter().flat_map(|p| [PathBuf::from(&p.text), Path::new(&p.text).join("MEMORY.md")]).filter(|f| f.is_file());
        out.extend(memory.map(|f| std::fs::canonicalize(&f).unwrap_or(f)));
        out
    }

    /// These files and those the rules close.
    pub(super) fn and(mut self, rules: Option<&Arc<Closed>>) -> Arc<Closed> {
        self.patterns.extend(rules.into_iter().flat_map(|c| c.patterns.iter().cloned()));
        Arc::new(self)
    }

    /// Whether a call names one of these files or folders, to open it or to write
    /// there, or searches through them with a command. (The search tools leave them
    /// out by themselves, so a `glob` says nothing.)
    pub(super) fn named_by(&self, name: &str, args: &Value, scope: &WorkspaceScope) -> bool {
        const PLACES: &[&str] = &["path", "file_path", "filepath", "file", "filename", "source", "uri", "url", "working_dir", "workdir", "media", "paths", "files", "file_paths"];
        let (name, args) = super::unwrapped(name, args);
        // (It names files of the skill, as they are called there.)
        if name == "skill" {
            return false;
        }
        let given = PLACES.iter().filter_map(|k| args.get(*k)).flat_map(|v| v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice)).filter_map(Value::as_str);
        // `HEAD:USER.md`; the words of the `rg` tool.
        let of_git = args.get("rev").and_then(Value::as_str).and_then(|r| r.split_once(':')).map(|(_, file)| file);
        let words: Vec<String> = args.get("args").filter(|_| name == "rg").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        let of_rg = rg_paths(&words);
        let whole = WorkspaceScope { restrict_to_workspace: false, ..scope.clone() };
        // (`plans/q1.md` for a server may be a file there: here it counts when it is one.)
        let served = name.starts_with("mcp_");
        let path = |t: &str| {
            let file = by_address(Word::new(t.trim())).text;
            crate::workspaces::resolve_scoped_path(&file, &whole).ok().filter(|p| !served || Path::new(&file).is_absolute() || p.exists())
        };
        let written = crate::coding::checkpoint::paths_for(&name, &args, scope);
        if given.chain(of_git).chain(of_rg.iter().map(String::as_str)).filter_map(path).chain(written).any(|p| self.reaches(&p)) {
            return true;
        }
        if !name.starts_with("mcp_") && !matches!(name.as_str(), "exec" | "exec_session" | "run_cli_app" | "crew" | "cron") {
            return false;
        }
        let call = Call::new(&name, &args, scope);
        call.commands.iter().any(|c| {
            // A folder that is packed or copied whole takes the memory with it.
            let packs = |r: &Run| matches!(r.program.as_str(), "tar" | "bsdtar" | "zip" | "7z" | "7za" | "compress-archive" | "cp" | "copy-item" | "xcopy" | "robocopy" | "rsync" | "scp");
            let around = |at: &Path| self.patterns.iter().any(|p| p.own && Path::new(&p.text).exists() && crate::workspaces::path_is_within(at, Path::new(&p.text)));
            let changes = |r: &Run| {
                let of_it = |e: &Effect| if matches!(e.role, Role::Reads | Role::Uses | Role::Maybe) { e.role == Role::Reads && packs(r) && around(&real_path(&e.path)) } else { self.holds(&real_path(&e.path)) };
                effects(r, c.cwd.as_deref()).iter().any(of_it)
            };
            let mut hit = c.runs.iter().any(changes);
            // (`npm run plans`, `cargo test memory`: a word, no folder.)
            let shows = c.runs.iter().any(|r| SHOWS.contains(&r.program.as_str()));
            readings(&c.text, c.dialect, &c.runs, c.cwd.as_deref(), self, &mut |way, files| {
                hit |= shows || way != Way::Opens || files.iter().any(|f| f.extension().is_some());
                !hit
            });
            hit
        })
    }

    /// Whether the owner wants to be asked about some of the files.
    pub(super) fn asks(&self) -> bool {
        self.patterns.iter().any(|p| p.asks.is_some())
    }

    /// The closed files of the owner's rules as they are now, outside a turn (a
    /// scheduled job's check, a command file's `!cmd`).
    pub fn now(cfg: &crate::config::Config, project: &Path) -> Option<Arc<Closed>> {
        super::Settings::load(cfg).guard_for(true, Some(project))?.closed
    }

    /// Whether this file is closed, by its path as it is.
    pub fn holds(&self, path: &Path) -> bool {
        let p = plain(path);
        self.patterns.iter().any(|x| x.closes(path, &p))
    }

    /// Whether a path somebody names is closed or, with a wildcard, may reach
    /// a closed file.
    pub fn reaches(&self, path: &Path) -> bool {
        // (`cat *.csv` right beside the memory is common work: what a wildcard stands
        // for there the files themselves tell, [`reached`]. `\\?\` holds none.)
        let front: PathBuf = Path::new(&crate::workspaces::clean_win_path(path)).components().take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?'])).collect();
        self.patterns.iter().any(|p| may_be(if p.own { &front } else { path }, &p.text) && !p.asks.as_ref().is_some_and(|a| a.opens(&p.text, path, &plain(path))))
    }

    /// The patterns that hold for programs with globs of their own. Those cannot
    /// let a single file through, so one the owner is asked about holds until
    /// all of its files that are there are open.
    fn shut(&self, root: &Path) -> Vec<&Pattern> {
        let open = |p: &Pattern| {
            let all = || Closed { patterns: vec![Pattern { asks: None, ..p.clone() }] }.files(root);
            p.asks.as_ref().is_some_and(Asks::opens_some) && !self.files(root).iter().any(|f| p.holds(&plain(f))) && !all().is_empty()
        };
        self.patterns.iter().filter(|p| !open(p)).collect()
    }

    /// Which of the files that were left out may be read once the owner agrees,
    /// and how he is asked. `folders`: where the output comes from.
    pub(super) fn may_be_asked(&self, folders: &[&Path]) -> Option<String> {
        const NAMED: usize = 3;
        if !self.asks() {
            return None;
        }
        let for_good = |f: &Path| self.patterns.iter().any(|p| p.asks.is_none() && p.holds(&plain(f)));
        let mut names: Vec<String> = Vec::new();
        for (i, d) in folders.iter().enumerate() {
            if !folders[..i].iter().any(|o| path_is_within(o, d)) {
                names.extend(self.files(d).iter().filter(|f| !for_good(f)).map(|f| f.strip_prefix(d).unwrap_or(f).to_string_lossy().replace('\\', "/")));
            }
        }
        let more = names.len().saturating_sub(NAMED);
        names.truncate(NAMED);
        let list = format!("{}{}", names.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() });
        (!names.is_empty()).then(|| format!("(The owner wants to be asked before these are read: {list}. If the task needs one, call read_file with its path, that asks them; else say that it was left out.)"))
    }

    /// Globs for ripgrep that leave the files out. They come last: the last
    /// one that matches a file decides.
    pub fn rg_globs(&self, root: &Path) -> Vec<String> {
        let globs = self.shut(root).into_iter().flat_map(|p| p.globs(root)).map(|g| if g.starts_with("**") { g } else { format!("/{g}") });
        globs.flat_map(|g| [format!("!{g}"), format!("!{g}/**")]).collect()
    }

    /// Pathspecs for Git: those that leave the files out, or only they.
    pub fn pathspecs(&self, root: &Path, out: bool) -> Vec<String> {
        let how = if out { "top,exclude,icase,glob" } else { "top,icase,glob" };
        self.shut(root).into_iter().flat_map(|p| p.globs(root)).flat_map(|g| [format!(":({how}){g}"), format!(":({how}){g}/**")]).collect()
    }

    /// Its patterns and what is open of them.
    fn key(&self) -> String {
        let mut out: Vec<String> = Vec::new();
        for p in &self.patterns {
            out.push(p.text.clone());
            if let Some(a) = &p.asks {
                out.push(format!("? {:?}", a.ordered));
                out.extend(a.allowed.list().iter().map(|x| format!("+ {}", x.text)));
            }
        }
        out.join("\n")
    }

    /// The closed files below `root`, and those the rules name with their full
    /// path. What tools and builds have put there is none of the owner's.
    pub fn files(&self, root: &Path) -> Arc<Vec<PathBuf>> {
        /// Looking again costs at most a twentieth of the time.
        struct Seen {
            at: Instant,
            took: Duration,
            files: Arc<Vec<PathBuf>>,
        }
        static SEEN: LazyLock<Mutex<HashMap<(String, String), Seen>>> = LazyLock::new(Default::default);
        /// Calls that run side by side do not all walk the same folder.
        static WALKS: Mutex<()> = Mutex::new(());
        let key = (root.to_string_lossy().into_owned(), self.key());
        let known = || SEEN.lock().unwrap_or_else(|p| p.into_inner()).get(&key).filter(|s| s.at.elapsed() < s.took * 20).map(|s| s.files.clone());
        if let Some(files) = known() {
            return files;
        }
        let _one = WALKS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(files) = known() {
            return files;
        }
        let started = Instant::now();
        let mut files = Vec::new();
        let mut left = MOST_ENTRIES;
        self.look(root, &mut left, started, &mut files);
        for (whole, _) in self.patterns.iter().map(|p| stem(&p.text)).filter(|(p, _)| is_absolute(p)) {
            // Up to the first folder with a wildcard in its name.
            let fixed: PathBuf = whole.split('/').take_while(|c| !c.contains(['*', '?'])).collect::<Vec<_>>().join("/").into();
            if fixed.components().count() > 1 && !path_is_within(root, &fixed) {
                self.look(&fixed, &mut left, started, &mut files);
            }
        }
        files.sort();
        files.dedup();
        let files = Arc::new(files);
        let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        if seen.len() > 60 {
            seen.clear();
        }
        seen.insert(key, Seen { at: Instant::now(), took: started.elapsed(), files: files.clone() });
        files
    }

    /// Nearest first: in a project too large to be seen whole, what lies deep
    /// is what is missed.
    fn look(&self, root: &Path, left: &mut usize, started: Instant, out: &mut Vec<PathBuf>) {
        // (Old versions of the memory hold most of it once more, and what stands in
        // several files `blanks` takes for a form that everybody knows.)
        let copies = self.patterns.iter().any(|p| p.own);
        let built = |n: &str| copies && n == ".versions" || crate::tools::made_by_tools(n) && !self.patterns.iter().any(|p| p.names_in(n));
        if root.is_file() {
            out.extend(self.holds(root).then(|| root.to_path_buf()));
            return;
        }
        let mut folders = VecDeque::from([root.to_path_buf()]);
        while let Some(dir) = folders.pop_front() {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                *left = left.saturating_sub(1);
                if *left == 0 || out.len() >= MOST_FILES || started.elapsed() > MOST_TIME {
                    return;
                }
                let path = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    if !e.file_name().to_str().is_some_and(built) {
                        folders.push_back(path);
                    }
                } else if self.holds(&path) {
                    out.push(path);
                }
            }
        }
    }

    /// Settings for the Git commands a shell runs: closed files show as
    /// "Binary files … differ" in every diff, also in the middle of a script.
    pub fn git_env(&self, folder: &Path, env: &mut Vec<(String, String)>) {
        let root = crate::coding::project::git_root(folder).unwrap_or_else(|| folder.to_path_buf());
        let globs: Vec<String> = self.shut(&root).into_iter().flat_map(|p| p.globs(&root)).collect();
        if globs.is_empty() {
            return;
        }
        // The user's own file is replaced by this one, so it goes first.
        let home = dirs::home_dir().unwrap_or_default();
        let set = std::fs::read_to_string(home.join(".gitconfig")).unwrap_or_default();
        let set = set.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim().eq_ignore_ascii_case("attributesfile")).map(|(_, v)| PathBuf::from(native_path(v.trim().trim_matches('"'))));
        let mut text = std::fs::read_to_string(set.unwrap_or_else(|| home.join(".config/git/attributes"))).unwrap_or_default();
        for g in globs {
            let quoted = |g: &str| if g.contains(' ') { format!("\"{g}\"") } else { g.to_string() };
            text.push_str(&format!("\n{} -diff\n{} -diff", quoted(&g), quoted(&format!("{g}/**"))));
        }
        let dir = crate::config::data_dir().join("cache");
        let file = dir.join(format!("closed-{:016x}.gitattributes", crate::tools::file_state::hash(text.as_bytes())));
        if !file.is_file() && (std::fs::create_dir_all(&dir).is_err() || std::fs::write(&file, &text).is_err()) {
            return;
        }
        crate::tools::shell_env::set_git(env, "core.attributesFile", &file.to_string_lossy().replace('\\', "/"));
    }
}

// ------------------------------------------------------ how a command reads

/// How a command gets at a closed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Way {
    /// By its name.
    Opens,
    /// It goes through a folder that holds one.
    Searches,
    /// Out of Git's history.
    Git,
}

/// Programs that show, copy or hand on what is in a file.
const SHOWS: &[&str] = &[
    "get-content", "cat", "head", "tail", "more", "less", "bat", "batcat", "nl", "tac", "rev", "sort", "uniq", "cut", "paste", "fold", "strings", "xxd", "od", "hexdump", "format-hex", "base64", "certutil", "sed", "awk", "gawk", "perl", "ruby", "python", "python3", "py", "node", "php", "jq", "yq", "diff", "comm",
    "grep", "egrep", "fgrep", "zgrep", "rg", "ag", "ack", "select-string", "findstr", "import-csv", "copy-item", "cp", "move-item", "mv", "rsync", "scp", "tar", "zip", "sh", "bash", "zsh", "powershell", "pwsh", "cmd",
];

/// Programs that load variables from a file and start another one.
const LOADERS: &[&str] = &["dotenv", "dotenvx", "dotenv-cli", "env-cmd", "direnv", "honcho", "foreman", "nf"];

/// Options whose value a program uses and does not show: `--env-file .env`,
/// `ssh -i key.pem`, `--ssl-certfile=x.pem`, `docker run -v ./.env:/app/.env`.
fn only_used(program: &str, option: &str) -> bool {
    static NAMES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)env|cert|key|identity|secret|ssl|tls|credential|volume|mount").expect("names"));
    let name = option.trim_start_matches(['-', '/']).split('=').next().unwrap_or("");
    name.len() > 2 && NAMES.is_match(name) || matches!((program, option), ("ssh" | "scp" | "sftp" | "rsync", "-i") | ("docker" | "podman", "-v") | ("invoke-webrequest", "-E")) || LOADERS.contains(&program)
}

/// The files and folders a search is given: without what it looks for and the
/// values of its options.
fn searched(program: &str, args: &[Word]) -> Vec<Word> {
    // Options with a value behind them: letters, and long ones.
    let (letters, long): (&str, &[&str]) = match program {
        "rg" => ("ABCmdgtTMjrE", &["--glob", "--iglob", "--type", "--type-not", "--max-count", "--max-depth", "--context", "--after-context", "--before-context", "--sort", "--sortr", "--color", "--colors", "--replace", "--threads", "--encoding", "--engine", "--max-columns", "--max-filesize", "--ignore-file", "--path-separator"]),
        "ag" | "ack" => ("ABCmG", &["--ignore", "--ignore-dir", "--depth", "--max-count", "--type"]),
        "select-string" => ("", &["-context", "-encoding", "-include", "-exclude", "-culture"]),
        "findstr" => ("", &[]),
        _ => ("ABCmdD", &["--max-count", "--context", "--after-context", "--before-context", "--include", "--exclude", "--exclude-dir", "--exclude-from", "--label", "--threads", "--max-depth"]),
    };
    let power = program == "select-string";
    let mut files = Vec::new();
    let (mut given, mut words) = (false, Vec::new());
    let mut i = 0;
    while let Some(w) = args.get(i) {
        i += 1;
        let t = w.text.as_str();
        let low = t.to_ascii_lowercase();
        if w.quoted || !(t.starts_with('-') && t.len() > 1 || program == "findstr" && t.starts_with('/')) {
            words.push(w.clone());
            continue;
        }
        // The last of some letters may take a value: `-rne KEY`.
        let last = if power || t.starts_with("--") { None } else { t.chars().last() };
        if last == Some('e') || t == "--regexp" || power && matches!(low.as_str(), "-pattern" | "-pat") {
            given = true;
            i += 1;
        } else if last == Some('f') || t == "--file" || power && matches!(low.as_str(), "-path" | "-literalpath") {
            // The patterns, or PowerShell's paths.
            given |= !power;
            while let Some(v) = args.get(i) {
                files.push(v.clone());
                i += 1;
                if !args.get(i).is_some_and(|n| n.listed) {
                    break;
                }
            }
        } else if low.starts_with("/c:") || low.starts_with("/g:") || t.starts_with("--regexp=") || t == "--files" {
            given = true;
        } else if last.is_some_and(|l| letters.contains(l)) || long.contains(&low.as_str()) {
            i += 1;
        }
    }
    files.extend(words.into_iter().skip(usize::from(!given)));
    files
}

/// The arguments without what an option leaves out (`--exclude .env`, zip's
/// `-x`, robocopy's `/XF`) or writes (`-o .env`, `-keyout key.pem`).
fn asked_for(r: &Run) -> Vec<Word> {
    static AWAY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^--?(?:(?:exclude|ignore|skip|omit)(?:-(?:dir|file|path|pattern|glob)s?|-from)?|out(?:put|file|-file)?|keyout)$").expect("away"));
    // (`strings -o`, `tar -O` are something else. `rsync -e "ssh -i key.pem"`
    // only says how to get there.)
    let away = |option: &str| AWAY.is_match(option) || matches!(option, "-o" | "-O") && !SHOWS.contains(&r.program.as_str()) || r.program == "rsync" && matches!(option, "-e" | "--rsh");
    let several = |option: &str| match r.program.as_str() {
        "zip" => option == "-x",
        "robocopy" => option.eq_ignore_ascii_case("/xf") || option.eq_ignore_ascii_case("/xd"),
        _ => false,
    };
    let mut out = Vec::new();
    let mut args = r.args.iter().peekable();
    while let Some(w) = args.next() {
        let option = w.text.split('=').next().unwrap_or("");
        if !w.quoted && several(&w.text) {
            while args.next_if(|v| !v.text.starts_with(['-', '/'])).is_some() {}
        } else if w.quoted || !away(option) {
            out.push(w.clone());
        } else if !w.text.contains('=') {
            // (`-Exclude .env, *.pem` in PowerShell.)
            args.next();
            while args.next_if(|v| v.listed).is_some() {}
        }
    }
    out
}

/// Whether a program with a window was told to work without one: then it
/// prints or converts what it is given (`soffice -headless -convert-to csv`,
/// `chrome --headless=new --dump-dom`, `code -`). They take one dash or two.
pub(super) fn works_unseen<'a>(args: impl IntoIterator<Item = &'a str>) -> bool {
    args.into_iter().any(|a| {
        let low = a.to_ascii_lowercase();
        // (A macro works by itself.)
        if low.starts_with("macro:") {
            return true;
        }
        let Some(option) = low.strip_prefix('-') else { return false };
        let option = option.trim_start_matches('-').split('=').next().unwrap_or("");
        option.is_empty() && low == "-" || option.starts_with("headless") || matches!(option, "convert-to" | "convert-images-to" | "cat" | "script-cat" | "print-to-file" | "print-to-pdf" | "dump-dom" | "screenshot")
    })
}

/// The words of a command that name files it shows or hands on. Programs that
/// only use a file, write it or look at its name do neither.
fn shown_by(run: &Run) -> Vec<Word> {
    let r = &Run { args: asked_for(run), ..run.clone() };
    let switch = |w: &Word| !w.quoted && (w.text.starts_with('-') && w.text.len() > 1 || r.dialect != Dialect::Posix && w.text.starts_with('/') && w.text.len() <= 3);
    let has = |list: &[&str]| r.args.iter().any(|a| list.contains(&a.text.as_str()));
    // `npx dotenv -e .env -- npm start`
    let program = match r.program.as_str() {
        "npx" | "pnpx" | "bunx" | "pnpm" | "yarn" => r.args.iter().map(|a| a.text.as_str()).find(|t| !t.starts_with('-') && !matches!(*t, "exec" | "dlx")).filter(|t| LOADERS.contains(t)).unwrap_or(&r.program),
        "python" | "python3" | "py" if r.args.windows(2).any(|w| w[0].text == "-m" && w[1].text == "dotenv") => "dotenv",
        p => p,
    };
    match program {
        // Written, taken away, or only its name.
        "set-content" | "add-content" | "out-file" | "clear-content" | "remove-item" | "rm" | "unlink" | "touch" | "mkdir" | "md" | "chmod" | "chown" | "attrib" | "icacls" | "truncate" | "shred" => Vec::new(),
        // `find "KEY" .env` of Windows looks into it; the one of Unix, which only
        // names files, takes words with a dash.
        "find" if r.dialect != Dialect::Posix && r.args.first().is_some_and(|w| w.quoted || w.text.starts_with('/')) && !r.args.iter().any(|w| !w.quoted && w.text.starts_with('-')) => searched("findstr", &run.args),
        "get-childitem" | "ls" | "dir" | "tree" | "find" | "fd" | "fdfind" | "get-item" | "test-path" | "test" | "[" | "[[" | "stat" | "du" | "basename" | "dirname" | "realpath" | "readlink" | "resolve-path" | "split-path" | "join-path" | "convert-path" | "write-output" | "write-host" | "echo" | "printf"
        | "set-location" | "cd" | "pushd" | "push-location" | "export" => Vec::new(),
        // Its size, its rights, a figure about it.
        "wc" | "file" | "get-itemproperty" | "get-filehash" | "get-acl" | "md5sum" | "sha1sum" | "sha224sum" | "sha256sum" | "sha384sum" | "sha512sum" | "shasum" | "b2sum" | "md5" | "cksum" => Vec::new(),
        // Opened in a window, for a person. (Without one a browser or an office
        // prints what it was given.)
        "explorer" | "invoke-item" | "start" | "start-process" | "open" | "xdg-open" | "code" | "cursor" | "subl" | "notepad" | "notepad++" | "chrome" | "msedge" | "firefox" | "excel" | "winword" | "powerpnt" | "acrobat" | "acrord32" | "vlc" | "mspaint" | "soffice" | "libreoffice"
            if !works_unseen(r.args.iter().map(|a| a.text.as_str())) => Vec::new(),
        // Used without being shown.
        "source" | "." | "ssh-add" => Vec::new(),
        "openssl" if has(&["-noout"]) => Vec::new(),
        // `gh secret set -f .env`
        "gh" if has(&["secret", "variable"]) => Vec::new(),
        "sed" if r.args.iter().any(|a| a.text == "-i" || a.text == "--in-place") => Vec::new(),
        p if LOADERS.contains(&p) => Vec::new(),
        // Git is asked about on its own ([`git_shows`]).
        "git" => Vec::new(),
        // A second name for the same file.
        "new-item" => (1..r.args.len()).filter(|i| matches!(r.args[i - 1].text.to_ascii_lowercase().as_str(), "-target" | "-value")).map(|i| r.args[i].clone()).collect(),
        // Where it copies to is written.
        "copy-item" | "cp" | "copy" | "xcopy" | "robocopy" | "rsync" | "move-item" | "mv" | "move" | "rename-item" | "ren" => {
            let named = r.args.iter().position(|w| w.text.eq_ignore_ascii_case("-destination"));
            let into = r.args.iter().position(|w| w.text == "-t" || w.text == "--target-directory");
            let mut list: Vec<Word> = (0..r.args.len()).filter(|i| ![named, into].iter().flatten().any(|n| *i == n + 1)).map(|i| r.args[i].clone()).filter(|w| !switch(w)).collect();
            if named.is_none() && into.is_none() && list.len() > 1 {
                list.pop();
            }
            list
        }
        "grep" | "egrep" | "fgrep" | "zgrep" | "rg" | "ag" | "ack" | "select-string" | "findstr" => searched(&run.program, &run.args),
        p => {
            // A program that stands in the command itself (`node -e "…"`) may
            // do anything with what it is given.
            let code = handed_on(r).is_some() && INTERPRETERS.contains(&p);
            let used = |o: &str| !code && only_used(p, o);
            let mut out = Vec::new();
            for (i, w) in r.args.iter().enumerate() {
                let front = i.checked_sub(1).map(|k| &r.args[k]).filter(|b| !b.quoted && b.text.starts_with('-') && !b.text.contains('='));
                if front.is_some_and(|b| used(&b.text)) {
                    continue;
                }
                let part = |t: &str| Word { text: t.trim_start_matches('@').to_string(), quoted: true, ..w.clone() };
                // `if=.env`, `file=@.env`, `--input=.env`, `-Path:.env`, `@.env`
                match w.text.split_once('=').or_else(|| w.text.split_once(':').filter(|(k, _)| switch(w) && k.len() > 2)) {
                    Some((k, v)) if !used(k) && !v.is_empty() => out.push(part(v)),
                    Some(_) => {}
                    None if w.text.starts_with('@') => out.push(part(&w.text)),
                    None => {}
                }
                out.push(w.clone());
            }
            out
        }
    }
}

/// Text of a program given on the command line that opens a file by its name:
/// `python -c "print(open('.env').read())"`.
fn opened_in(code: &str) -> Vec<String> {
    static OPEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)\b(?:(open|read_text|read_csv|read_excel|read_json|read_table|load_workbook|readFileSync|readFile|createReadStream|openAsBlob|ReadAllText|ReadAllLines|ReadAllBytes|ReadLines|OpenText|OpenRead|file_get_contents|readfile|fopen|Path)\s*\(|(?:StreamReader|File\.read|File\.open|File\.foreach|IO\.read)[\s(]+)\s*[rbfu]{0,2}(['"`])([^'"`\n]{1,300})['"`]\s*(?:,\s*['"]([a-z+]{1,4})['"])?"#,
        )
        .expect("open")
    });
    // (`Path('.env').exists()` opens nothing, `load_dotenv(Path('.env'))` shows nothing.)
    static READS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*\)\s*\.\s*(?:read_text|read_bytes|open)").expect("reads"));
    OPEN.captures_iter(code)
        .filter(|c| !c.get(4).is_some_and(|m| m.as_str().starts_with(['w', 'a', 'x']) && !m.as_str().contains('+')))
        .filter(|c| !c.get(1).is_some_and(|m| m.as_str().eq_ignore_ascii_case("path")) || READS.is_match(&code[c.get(0).map_or(0, |m| m.end())..]))
        .map(|c| c[3].replace("\\\\", "\\"))
        .collect()
}

/// Files a shell opens itself: `cat < .env`, `done < .env`, cmd.exe's `for /f
/// %i in (.env)`. (`Run.reads` says the same once it is there.)
fn sources(text: &str, d: Dialect) -> Vec<String> {
    static FROM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:^|[^<])<\s*(?:"([^"\n]+)"|'([^'\n]+)'|([^\s<>|&;()"']+))"#).expect("from"));
    static LINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\bfor\s+/f\s+(?:"[^"]*"\s+)?%%?\w\s+in\s+\(\s*"?([^)"']+)"#).expect("lines"));
    let re: &Regex = match d {
        Dialect::PowerShell => return Vec::new(),
        _ => &FROM,
    };
    let mut out: Vec<String> = re.captures_iter(text).filter_map(|c| (1..4).find_map(|i| c.get(i)).map(|m| m.as_str().to_string())).collect();
    if d == Dialect::Cmd {
        out.extend(LINES.captures_iter(text).map(|c| c[1].trim().to_string()));
    }
    out
}

/// What the variables of a line stand for, as far as it says so itself:
/// `f=.env; cat "$f"`, `for f in .env*; do …`, `$p = '.env'`.
fn variables(text: &str, d: Dialect) -> Vec<(String, String)> {
    static POSIX: LazyLock<[Regex; 2]> = LazyLock::new(|| [Regex::new(r#"(?m)(?:^|[\s;&|(])([A-Za-z_]\w*)=("[^"\n]*"|'[^'\n]*'|[^\s;&|()<>"']+)"#).expect("set"), Regex::new(r"\bfor\s+([A-Za-z_]\w*)\s+in\s+([^;\n]+)").expect("for")]);
    static POWER: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            Regex::new(r"\$(?:\w+:)?(\w+)\s*=\s*([^;\n|]+)").expect("set"),
            Regex::new(r"(?i)\bforeach\s*\(\s*\$(\w+)\s+in\s+([^{]+)\)").expect("foreach"),
            // `'.env', 'a.txt' | ForEach-Object { Get-Content $_ }`
            Regex::new(r#"()((?:(?:'[^'\n]+'|"[^"\n]+")\s*,?\s*)+)\|"#).expect("piped"),
        ]
    });
    static CMD: LazyLock<[Regex; 2]> = LazyLock::new(|| [Regex::new(r#"(?i)\bset\s+"?(\w+)=([^"&|\n]+)"#).expect("set"), Regex::new(r"(?i)\bfor\s+(?:/\w\s+)?%%?(\w)\s+in\s+\(([^)]+)\)").expect("for")]);
    static WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]*)"|'([^']*)'|([^\s,"'()@]+)"#).expect("words"));
    let list: &[Regex] = match d {
        Dialect::Posix => &*POSIX,
        Dialect::PowerShell => &*POWER,
        Dialect::Cmd => &*CMD,
    };
    let mut out = Vec::new();
    for c in list.iter().flat_map(|re| re.captures_iter(text)) {
        let name = if c[1].is_empty() { "_" } else { &c[1] };
        for w in WORDS.captures_iter(&c[2]) {
            if let Some(v) = (1..4).find_map(|i| w.get(i)).map(|m| m.as_str().trim()).filter(|v| !v.is_empty() && !v.starts_with(['$', '-'])) {
                out.push((name.to_string(), v.to_string()));
            }
        }
    }
    out
}

/// The word with a variable of the line put in, for each value it may have.
fn stands_for(w: &Word, vars: &[(String, String)], d: Dialect) -> Vec<Word> {
    let mut out = Vec::new();
    for (name, v) in vars {
        let marks = match d {
            Dialect::Cmd => [format!("%{name}%"), format!("%%{name}"), format!("%{name}")],
            _ => [format!("${{{name}}}"), format!("$({name})"), format!("${name}")],
        };
        if let Some(m) = marks.iter().find(|m| w.text.contains(m.as_str())) {
            out.push(Word { text: w.text.replace(m.as_str(), v), quoted: true, ..w.clone() });
        }
    }
    out
}

/// Whether this search goes through folders.
fn digs(r: &Run, text: &str) -> bool {
    let has = |list: &[&str]| r.args.iter().any(|a| !a.quoted && list.iter().any(|l| a.text.eq_ignore_ascii_case(l)));
    let letter = |c: char| r.args.iter().any(|a| !a.quoted && a.text.starts_with('-') && !a.text.starts_with("--") && a.text.len() <= 6 && a.text[1..].chars().all(|x| x.is_ascii_alphabetic()) && a.text.contains(c));
    match r.program.as_str() {
        "grep" | "egrep" | "fgrep" | "zgrep" => letter('r') || letter('R') || has(&["--recursive", "--dereference-recursive", "--directories=recurse"]),
        "rg" | "ag" | "ack" => {
            // `git diff | rg foo` looks through what it is given.
            static FED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\|\s*(?:rg|ag|ack)(?:\.exe)?\b").expect("fed"));
            !has(&["--files", "--type-list"]) && !(FED.is_match(text) && searched(&r.program, &r.args).is_empty())
        }
        "findstr" => r.args.iter().any(|a| a.text.starts_with('/') && a.text.len() <= 5 && a.text.to_ascii_lowercase().contains('s') && !a.text.contains(':')),
        _ => false,
    }
}

/// Whether a search leaves this closed file out by itself or was told to.
fn passes_over(r: &Run, file: &Path, root: &Path) -> bool {
    let below = below(file, root);
    let name = below.rsplit('/').next().unwrap_or("").to_string();
    // A glob may name the file, its path, or a folder it lies in.
    let glob = |g: &str| {
        let g = g.trim_start_matches('/').trim_end_matches('/');
        fits(g, &below) || below.starts_with(&format!("{}/", g.trim_end_matches("/**").to_lowercase()))
    };
    let mut values: Vec<(String, String)> = Vec::new();
    for (i, a) in r.args.iter().enumerate() {
        match a.text.split_once('=') {
            Some((k, v)) if k.starts_with("--") => values.push((k.to_string(), v.to_string())),
            _ if a.text.starts_with('-') => values.extend(r.args.get(i + 1).map(|v| (a.text.clone(), v.text.clone()))),
            _ => {}
        }
    }
    let of = |keys: &[&str]| values.iter().filter(|(k, _)| keys.contains(&k.as_str())).map(|(_, v)| v.trim_matches(['"', '\'']).to_string()).collect::<Vec<_>>();
    if matches!(r.program.as_str(), "rg" | "ag" | "ack") {
        let has = |list: &[&str]| r.args.iter().any(|a| list.contains(&a.text.as_str()));
        let hidden = below.split('/').any(|p| p.starts_with('.')) && !has(&["--hidden", "-.", "-uu", "-uuu", "--unrestricted"]);
        let ignored = !has(&["--no-ignore", "-u", "-uu", "-uuu", "--no-ignore-vcs", "-I"]) && crate::tools::is_ignored(file);
        let globs = of(&["-g", "--glob", "--iglob"]);
        let out = globs.iter().filter_map(|g| g.strip_prefix('!')).any(glob);
        let mut wanted = globs.iter().filter(|g| !g.starts_with('!')).peekable();
        let unasked = wanted.peek().is_some() && !wanted.any(|g| glob(g));
        let types = of(&["-t", "--type"]);
        return hidden || ignored || out || unasked || !types.is_empty() && !types.iter().any(|t| super::checks::ext_of(&name) == *t);
    }
    let include = of(&["--include"]);
    !include.is_empty() && !include.iter().any(|g| fits(g, &name)) || of(&["--exclude"]).iter().any(|g| fits(g, &name)) || of(&["--exclude-dir"]).iter().any(|g| below.split('/').rev().skip(1).any(|p| fits(g.trim_end_matches('/'), p)))
}

/// Whether `glob` stands for a file, by its name or its path. `*` crosses
/// folders, as it does for `find -path` and in Git.
fn fits(glob: &str, below: &str) -> bool {
    let body = regex::escape(&glob.trim_matches(['"', '\'']).replace('\\', "/").to_lowercase()).replace(r"\*", ".*").replace(r"\?", ".");
    let name = below.rsplit('/').next().unwrap_or(below);
    Regex::new(&format!("^(?:{body})$")).is_ok_and(|re| re.is_match(name) || re.is_match(below) || re.is_match(&format!("./{below}")))
}

/// Whether a command that lists names (`find . -name '*.ts'`, `git ls-files
/// src`) would name this file, which lies below `place`.
fn lists(r: &Run, file: &Path, place: &Path, at: &Path) -> bool {
    let below = below(file, place);
    let words: Vec<String> = r.args.iter().map(|w| w.text.to_lowercase()).collect();
    let word = |i: Option<usize>| i.and_then(|i| words.get(i)).map_or("", String::as_str);
    let (mut asked, mut wanted, mut barred) = (false, false, false);
    let mut option = String::new();
    for (i, t) in words.iter().enumerate() {
        // `-Include *.ts,*.tsx`: all of them belong to the option.
        if !r.args[i].listed {
            option = word(i.checked_sub(1)).to_string();
        }
        match option.as_str() {
            "-name" | "-iname" | "-path" | "-ipath" | "-wholename" | "-filter" | "-include" | "-g" | "--glob" | "--iglob" => {
                if matches!(word(i.checked_sub(2)), "!" | "\\!" | "-not") || word(Some(i + 1)) == "-prune" || t.starts_with('!') {
                    barred |= fits(t.trim_start_matches('!'), &below);
                } else {
                    asked = true;
                    wanted |= fits(t, &below);
                }
            }
            "-exclude" | "--exclude" => barred |= fits(t, &below),
            "--extension" => {
                asked = true;
                wanted |= below.ends_with(&format!(".{t}"));
            }
            "-type" | "-maxdepth" | "-mindepth" | "-depth" | "-size" | "-mtime" | "-mmin" | "-newer" | "-user" | "-perm" | "-attributes" | "-c" => {}
            _ if t.starts_with(['-', '!', '(', ')', '\\', '/']) && !t.contains('*') || t.is_empty() || t == "ls-files" => {}
            _ if at.join(t).is_dir() => {}
            _ => {
                asked = true;
                // (fd looks for a part of the name.)
                wanted |= fits(t, &below) || matches!(r.program.as_str(), "fd" | "fdfind") && below.rsplit('/').next().is_some_and(|n| n.contains(t.as_str()));
            }
        }
    }
    if barred || asked && !wanted {
        return false;
    }
    let posix = r.dialect == Dialect::Posix;
    let letter = |c: char| r.args.iter().any(|w| w.text.starts_with('-') && !w.text.starts_with("--") && w.text.contains(c));
    let long = |o: &str| words.iter().any(|w| w == o);
    let dots = below.split('/').any(|p| p.starts_with('.'));
    match r.program.as_str() {
        "git" => !crate::tools::is_ignored(file),
        "rg" | "ag" => !passes_over(r, file, place),
        "fd" | "fdfind" => (!dots || asked || letter('H') || letter('u') || long("--hidden")) && (letter('I') || letter('u') || !crate::tools::is_ignored(file)),
        "get-childitem" => {
            let deep = if posix { letter('R') || long("--recursive") } else { words.iter().any(|w| w.starts_with("-r") || w == "-s" || w.contains("/s")) };
            (!posix || asked || !dots || letter('a') || letter('A') || long("--all")) && (posix && asked || deep || !below.contains('/'))
        }
        _ => true,
    }
}

/// The closed files (seen from here) a command names for the next one: `echo
/// .env | xargs cat`, `Get-ChildItem -Recurse | Select-String KEY`, `git
/// ls-files | xargs grep x`. `None`: it names no files.
fn names(r: &Run, at: &Path, closed: &Closed) -> Option<Vec<String>> {
    let has = |list: &[&str]| r.args.iter().any(|a| list.contains(&a.text.as_str()));
    let lists = match r.program.as_str() {
        "write-output" | "write-host" | "printf" | "join-path" | "resolve-path" | "convert-path" | "get-item" | "realpath" | "readlink" => {
            let paths = command_risk::paths_of(r, Some(at));
            return Some(paths.iter().filter(|p| closed.reaches(p) || !reached(p, closed, r.dialect, false).is_empty()).map(|p| below(p, at)).collect());
        }
        "get-childitem" | "find" | "fd" | "fdfind" => true,
        "rg" | "ag" => has(&["--files", "-l", "--files-with-matches"]),
        "git" => git_words(r).first().is_some_and(|w| w == "ls-files"),
        _ => false,
    };
    lists.then(|| listed(r, at, closed))
}

fn listed(r: &Run, at: &Path, closed: &Closed) -> Vec<String> {
    let mut places: Vec<PathBuf> = command_risk::paths_of(r, Some(at)).into_iter().filter(|p| p.is_dir()).collect();
    if places.is_empty() {
        places.push(at.to_path_buf());
    }
    let mut out = Vec::new();
    for d in places {
        let files = closed.files(&d);
        out.extend(files.iter().filter(|f| path_is_within(&d, f) && lists(r, f, &d, at)).map(|f| below(f, at)));
    }
    out
}

/// Whether a name gets through a command between the one that lists and the one
/// that reads: `git ls-files | grep '\.ts$' | xargs cat`. `None`: names do not
/// come through it at all.
fn lets_through(r: &Run, name: &str) -> Option<bool> {
    const PASS: &[&str] = &["head", "tail", "sort", "uniq", "sed", "awk", "tr", "cut", "tee", "where-object", "select-object", "sort-object", "foreach-object", "get-item", "xargs", "write-output", "read"];
    if !matches!(r.program.as_str(), "grep" | "egrep" | "fgrep" | "rg") {
        return PASS.contains(&r.program.as_str()).then_some(true);
    }
    let given = r.args.iter().position(|a| a.text == "-e").map(|i| i + 1);
    let Some(w) = given.and_then(|i| r.args.get(i)).or_else(|| r.args.iter().find(|a| a.quoted || !a.text.starts_with('-'))) else { return Some(true) };
    let turned = r.args.iter().any(|a| a.text == "--invert-match" || a.text.starts_with('-') && !a.text.starts_with("--") && a.text.contains('v'));
    // In grep's plain syntax `\|` is what `|` is here.
    let pattern = if r.program == "grep" { w.text.replace("\\|", "|") } else { w.text.clone() };
    Some(Regex::new(&format!("(?i){pattern}")).map_or(true, |re| (re.is_match(name) || re.is_match(&format!("./{name}"))) != turned))
}

/// Where a command that shows files gets their names from, when it does not say
/// them itself.
#[derive(PartialEq)]
enum Given {
    /// `… | xargs cat`, `Get-Item x | Get-Content`
    Piped,
    /// `cat $(…)`, `for f in $(…); do cat "$f"; done`
    Inside,
}

/// `spread`: names may come from an inner command or a pipe.
fn is_given(r: &Run, shown: &[Word], at: &Path, spread: bool) -> Option<Given> {
    let shows = |t: &str| SHOWS.contains(&t.rsplit(['/', '\\']).next().unwrap_or(t).trim_end_matches(".exe"));
    if matches!(r.program.as_str(), "xargs" | "parallel") {
        return r.args.iter().any(|a| shows(&a.text)).then_some(Given::Piped);
    }
    let open = |w: &Word| w.text.contains(['$', '%']) && command_risk::paths_of(&Run { args: vec![w.clone()], ..r.clone() }, Some(at)).is_empty();
    // (`Where-Object { … }` has an inner command too, but shows no file.)
    if shows(&r.program) && shown.iter().any(|w| w.dynamic && w.text.is_empty() || spread && open(w)) {
        return Some(Given::Inside);
    }
    // Cmdlets take the files themselves out of the pipe, other programs text.
    let cmdlet = matches!(r.program.as_str(), "get-content" | "select-string" | "import-csv" | "copy-item" | "move-item" | "format-hex");
    (r.dialect == Dialect::PowerShell && shown.is_empty() && cmdlet).then_some(Given::Piped)
}

/// Whether the commands around `runs[i]` give it a closed file.
fn is_handed(runs: &[Run], i: usize, given: Given, here: &Path, closed: &Closed) -> bool {
    let named = |r: &Run| names(r, r.cwd.as_deref().unwrap_or(here), closed);
    if given == Given::Inside {
        return runs.iter().enumerate().any(|(k, r)| k != i && named(r).is_some_and(|n| !n.is_empty()));
    }
    let mut filters: Vec<&Run> = Vec::new();
    for r in runs[..i].iter().rev() {
        if let Some(found) = named(r) {
            if found.iter().any(|n| filters.iter().all(|f| lets_through(f, n) == Some(true))) {
                return true;
            }
        }
        // (`$_.Length` in a filter's block is no command of the pipe.)
        if r.program.starts_with('$') {
            continue;
        }
        if lets_through(r, "").is_none() {
            return false;
        }
        filters.push(r);
    }
    false
}

/// `file:///C:/x/.env` as the path it is (curl and browsers take such).
fn by_address(w: Word) -> Word {
    match w.text.get(..7).filter(|t| t.eq_ignore_ascii_case("file://")) {
        Some(_) => Word { text: crate::coding::lsp::uri_to_path(&format!("file://{}", &w.text[7..])).to_string_lossy().into_owned(), quoted: true, ..w },
        None => w,
    }
}

/// Whether a command line shows a file `pattern` keeps closed, and how.
/// `folder`: where it starts.
pub(super) fn reads(text: &str, dialect: Dialect, runs: &[Run], folder: Option<&Path>, pattern: &str) -> Option<Way> {
    let mut way = None;
    each_reading(text, dialect, runs, folder, pattern, &mut |w, _| {
        way = Some(w);
        false
    });
    way
}

/// Every place where a command line shows files `pattern` keeps closed: how, and
/// which of them it names. `found` says whether to go on.
pub(super) fn each_reading(text: &str, dialect: Dialect, runs: &[Run], folder: Option<&Path>, pattern: &str, found: &mut dyn FnMut(Way, Vec<PathBuf>) -> bool) {
    readings(text, dialect, runs, folder, &Closed { patterns: vec![Pattern::new(pattern)] }, found);
}

/// [`each_reading`] of any of the files of `closed`.
fn readings(text: &str, dialect: Dialect, runs: &[Run], folder: Option<&Path>, closed: &Closed, found: &mut dyn FnMut(Way, Vec<PathBuf>) -> bool) {
    /// The values go to a program and nobody sees them: `export $(grep -v '^#'
    /// .env | xargs)`, `source <(…)`, `eval "$(…)"`.
    static LOADS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:\b(?:export|env)\s+\$|(?:\bsource|(?:^|[\s;&])\.)\s+<|\beval\s+["']?\$)\([^()]*\)["']?"#).expect("loads"));
    let here = folder.map(Path::to_path_buf).unwrap_or_default();
    let loaded = (dialect == Dialect::Posix && LOADS.is_match(text)).then(|| LOADS.replace_all(text, " true ").into_owned());
    let others = loaded.as_deref().map(|t| command_risk::runs(t, dialect, folder));
    let (text, runs) = (loaded.as_deref().unwrap_or(text), others.as_deref().unwrap_or(runs));
    let vars = variables(text, dialect);
    let spread = text.contains(['|', '`']) || text.contains("$(") || text.contains("<(");
    for (i, r) in runs.iter().enumerate() {
        let at = r.cwd.clone().unwrap_or_else(|| here.clone());
        if let Some(args) = git_args(r) {
            let args: Vec<Word> = args.iter().map(|w| stands_for(w, &vars, dialect).pop().unwrap_or_else(|| w.clone())).collect();
            let at = args.windows(2).filter(|w| w[0].text == "-C").fold(at.clone(), |at, w| at.join(&w[1].text));
            if git_shows(&Run { program: "git".into(), args, ..r.clone() }, text, &at, closed) && !found(Way::Git, Vec::new()) {
                return;
            }
            if r.program == "git" {
                continue;
            }
        }
        let shown = shown_by(r);
        let all = shown.iter().flat_map(|w| std::iter::once(w.clone()).chain(stands_for(w, &vars, dialect))).map(by_address).collect();
        let paths = command_risk::paths_of(&Run { args: all, ..r.clone() }, Some(&at));
        if let Some(named) = named_of(&paths, closed, r.dialect) {
            if !found(Way::Opens, named) {
                return;
            }
        }
        if digs(r, text) {
            let places = if shown.is_empty() { vec![at.clone()] } else { paths };
            let shows = |d: &PathBuf| !reached(d, closed, r.dialect, true).is_empty() || d.is_dir() && closed.files(d).iter().any(|f| path_is_within(d, f) && !passes_over(r, f, d));
            if places.iter().any(shows) && !found(Way::Searches, Vec::new()) {
                return;
            }
        }
        if is_given(r, &shown, &at, spread).is_some_and(|g| is_handed(runs, i, g, &here, closed)) && !found(Way::Searches, Vec::new()) {
            return;
        }
        // `find . -name '*.env' -exec cat {} +`
        let exec = r.args.iter().position(|a| matches!(a.text.as_str(), "-exec" | "-execdir" | "-ok" | "-x" | "-X" | "--exec")).filter(|_| matches!(r.program.as_str(), "find" | "fd" | "fdfind"));
        if let Some(k) = exec.filter(|k| r.args[k + 1..].iter().any(|a| SHOWS.contains(&a.text.as_str()))) {
            if !listed(&Run { args: r.args[..k].to_vec(), ..r.clone() }, &at, closed).is_empty() && !found(Way::Searches, Vec::new()) {
                return;
            }
        }
    }
    let word = |t: String| Word { text: t, quoted: true, ..Default::default() };
    let from = sources(text, dialect).into_iter().map(word).flat_map(|w| stands_for(&w, &vars, dialect).into_iter().chain([w])).map(|w| w.text);
    let opened: Vec<PathBuf> = from.chain(opened_in(text)).map(|p| here.join(native_path(&p))).collect();
    if let Some(named) = named_of(&opened, closed, dialect) {
        found(Way::Opens, named);
    }
}

/// The closed files among some paths, and those their wildcards stand for.
/// `None`: none of the paths comes near one.
fn named_of(paths: &[PathBuf], closed: &Closed, dialect: Dialect) -> Option<Vec<PathBuf>> {
    let (mut near, mut out) = (false, Vec::new());
    for p in paths {
        let there = reached(p, closed, dialect, false);
        let itself = closed.reaches(p);
        near |= itself || !there.is_empty();
        if itself && there.is_empty() && !p.to_string_lossy().contains(['*', '?']) {
            out.push(p.clone());
        }
        out.extend(there);
    }
    near.then_some(out)
}

/// The closed files a wildcard stands for of those that are there
/// (`Get-Content *`, `cat .en[v]`, `cat .{env,x}`), with `below` also those in a
/// folder it stands for (`grep -r KEY *`). In Bash `*` leaves out names that
/// begin with a dot.
fn reached(path: &Path, closed: &Closed, dialect: Dialect, below: bool) -> Vec<PathBuf> {
    const WILD: &[char] = &['*', '?', '[', '{'];
    let p = plain(path);
    if !p.contains(WILD) {
        return Vec::new();
    }
    let fixed: Vec<&str> = p.split('/').take_while(|c| !c.contains(WILD)).collect();
    let folder = PathBuf::from(fixed.join("/"));
    if fixed.len() < 2 || !folder.is_dir() {
        return Vec::new();
    }
    let mut body = String::new();
    let mut braces = 0;
    for (i, c) in p.char_indices() {
        match c {
            '*' => body.push_str("[^/]*"),
            '?' => body.push_str("[^/]"),
            '[' if p[i..].contains(']') => body.push('['),
            ']' => body.push(']'),
            '!' if body.ends_with('[') => body.push('^'),
            '{' if p[i..].contains('}') => {
                braces += 1;
                body.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                body.push(')');
            }
            ',' if braces > 0 => body.push('|'),
            c => body.push_str(&regex::escape(&c.to_string())),
        }
    }
    let Ok(re) = Regex::new(&format!("^{body}{}$", if below { "(?:/.*)?" } else { "" })) else { return Vec::new() };
    // The name the first wildcard stands for.
    let nth = fixed.len();
    let dots = dialect != Dialect::Posix || p.split('/').nth(nth).is_some_and(|n| n.starts_with('.'));
    let stands_for = |f: &str| re.is_match(f) && (dots || !f.split('/').nth(nth).is_some_and(|n| n.starts_with('.')));
    closed.files(&folder).iter().filter(|f| stands_for(&plain(f))).cloned().collect()
}

/// The files ripgrep's own arguments name (the tool `rg`).
pub(super) fn rg_paths(args: &[String]) -> Vec<String> {
    let words: Vec<Word> = args.iter().map(|t| Word { text: t.clone(), ..Default::default() }).collect();
    searched("rg", &words).into_iter().map(|w| w.text).collect()
}

// --------------------------------------------------------------------- git

/// What Git answers, or nothing.
fn ask_git(folder: &Path, args: &[String]) -> String {
    let mut c = crate::coding::git::command(folder);
    c.args(args).current_dir(folder).env("GIT_OPTIONAL_LOCKS", "0").stdin(std::process::Stdio::null());
    c.output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// Whether the object of this name is the content of a file: `git show
/// 73bcb9e` prints it, whatever it is called.
pub(crate) fn is_blob(folder: &Path, name: &str) -> bool {
    static KNOWN: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);
    if !(7..=64).contains(&name.len()) || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let key = format!("{}|{name}", plain(folder));
    if let Some(known) = KNOWN.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return *known;
    }
    let kind = ask_git(folder, &["cat-file".into(), "-t".into(), name.into()]);
    let blob = kind.trim() == "blob";
    // (What is not there yet may come.)
    if !kind.trim().is_empty() {
        KNOWN.lock().unwrap_or_else(|p| p.into_inner()).insert(key, blob);
    }
    blob
}

/// Whether Git keeps one of the closed files: only then can it show it.
/// `before`: also one that has been committed at some time.
fn kept_by_git(root: &Path, closed: &Closed, before: bool) -> bool {
    if closed.files(root).iter().any(|f| path_is_within(root, f) && !crate::tools::is_ignored(f)) {
        return true;
    }
    // Added before it was ignored, or gone from the folder.
    let specs = closed.pathspecs(root, false);
    let finds = |args: &[&str]| !ask_git(root, &args.iter().map(|a| a.to_string()).chain(specs.clone()).collect::<Vec<_>>()).trim().is_empty();
    !specs.is_empty() && (finds(&["ls-files", "-z", "--"]) || before && finds(&["log", "--all", "-1", "--format=%h", "--"]))
}

/// A `.gitattributes` of the project that has a closed file shown again.
fn shown_again(root: &Path, closed: &Closed) -> bool {
    let files = closed.files(root);
    let mut folders: BTreeSet<&Path> = files.iter().flat_map(|f| f.ancestors().skip(1)).filter(|d| path_is_within(root, d)).collect();
    folders.insert(root);
    let texts: Vec<(PathBuf, PathBuf)> = folders.into_iter().map(|d| (d.to_path_buf(), d.join(".gitattributes"))).chain([(root.to_path_buf(), root.join(".git/info/attributes"))]).collect();
    let shows = |attrs: &str| attrs.split_whitespace().any(|a| a == "diff" || a == "!diff" || a.starts_with("diff="));
    texts.into_iter().filter_map(|(d, f)| std::fs::read_to_string(f).ok().map(|t| (d, t))).any(|(d, t)| {
        let patterns: Vec<&str> = t.lines().filter_map(|l| l.trim().split_once(char::is_whitespace)).filter(|(_, a)| shows(a)).map(|(p, _)| p.trim_start_matches('/').trim_start_matches("**/")).collect();
        files.iter().filter(|f| path_is_within(&d, f)).any(|f| patterns.iter().any(|p| fits(p, &below(f, &d))))
    })
}

/// What Git is given when this command runs it, also behind variables and
/// programs that run others: `GIT_PAGER=cat git show`, `timeout 9 git show x`.
fn git_args(r: &Run) -> Option<&[Word]> {
    const RUN_OTHERS: &[&str] = &["env", "timeout", "time", "command", "exec", "nohup", "nice", "sudo", "winpty", "stdbuf", "xargs", "parallel", "busybox", "builtin", "start", "start-process"];
    if r.program == "git" {
        return Some(&r.args);
    }
    let sets = r.dialect == Dialect::Posix && !r.head.quoted && r.head.text.contains('=');
    let i = r.args.iter().position(|a| a.text.rsplit(['/', '\\']).next().is_some_and(|n| n.eq_ignore_ascii_case("git") || n.eq_ignore_ascii_case("git.exe")))?;
    (sets || RUN_OTHERS.contains(&r.program.as_str())).then(|| &r.args[i + 1..])
}

/// Words that keep Git from showing more than names and counts.
fn only_names(r: &Run) -> bool {
    r.args.iter().any(|a| matches!(a.text.as_str(), "--stat" | "--name-only" | "--name-status" | "--numstat" | "--shortstat" | "--summary" | "--dirstat" | "--quiet" | "-s" | "--no-patch") || a.text.starts_with("--stat="))
}

/// A Git command that would show a closed file: `show HEAD:.env`, `blame
/// .env`, `diff -- .env`, `grep`, or around what keeps it out of diffs
/// ([`Closed::git_env`]).
fn git_shows(r: &Run, text: &str, folder: &Path, closed: &Closed) -> bool {
    let words = git_words(r);
    let Some(sub) = words.first().map(String::as_str) else { return false };
    let root = crate::coding::project::git_root(folder).unwrap_or_else(|| folder.to_path_buf());
    let has = |list: &[&str]| r.args.iter().any(|a| list.contains(&a.text.as_str()));
    let starts = |list: &[&str]| r.args.iter().any(|a| list.iter().any(|l| a.text.starts_with(l)));
    // Pathspecs that leave files out, and what they leave out.
    let bars: Vec<String> = r.args.iter().filter_map(|a| a.text.strip_prefix(":!").or_else(|| a.text.strip_prefix(":^")).or_else(|| a.text.strip_prefix(":(").and_then(|t| t.split_once(')')).filter(|(m, _)| m.contains("exclude")).map(|(_, p)| p))).map(|p| p.trim_start_matches("**/").trim_end_matches("/**").trim_end_matches('/').to_string()).collect();
    let barred = |f: &Path| {
        let below = below(f, &root);
        bars.iter().any(|b| fits(b, &below) || below.starts_with(&format!("{}/", b.to_lowercase())))
    };
    let file = |p: &str| closed.reaches(&folder.join(native_path(p)));
    // `HEAD:.env`, `:0:.env`; `HEAD:./x` is seen from here, `C:\x` is a path.
    let named = |w: &str| match w.split_once(':') {
        _ if w.starts_with(":!") || w.starts_with(":^") => false,
        Some(("", p)) if p.starts_with('(') => p.split_once(')').is_some_and(|(magic, p)| !magic.contains("exclude") && file(p)),
        Some((rev, p)) if !(rev.len() == 1 && p.starts_with(['/', '\\'])) && !p.is_empty() => {
            let p = p.split_once(':').filter(|(n, _)| rev.is_empty() && n.len() == 1).map_or(p, |(_, p)| p);
            if p.starts_with("./") || p.starts_with("../") { file(p) } else { closed.reaches(&root.join(p)) }
        }
        _ => file(w),
    };
    let rest = &words[1..];
    let there = || kept_by_git(&root, closed, false);
    match sub {
        "show" | "cat-file" | "blame" | "annotate" | "diff" | "difftool" | "log" | "whatchanged" | "format-patch" | "archive" | "stash" | "range-diff" => {
            if sub == "stash" && rest.first().is_none_or(|w| w != "show") {
                return false;
            }
            // `git log -- .env` names commits, `git diff --stat` files.
            let shows_text = !matches!(sub, "log" | "stash") || has(&["-p", "--patch", "-u", "--cc"]) || starts(&["-U", "-S", "-G", "-L", "--unified"]);
            let object = |w: &String| w.contains(':') && !w.starts_with(":(") && named(w) || is_blob(folder, w);
            let lines = r.args.iter().filter(|a| a.text.starts_with("-L")).any(|a| a.text.rsplit_once(':').is_some_and(|(_, p)| file(p)));
            // What takes the cover off: options, settings, attributes.
            let low = text.to_ascii_lowercase();
            let off = ["core.attributesfile", "diff.external", ".textconv", "git_config", "git_attr", "git_external_diff", "--extcmd"].iter().any(|k| low.contains(k));
            let bare = has(&["--text", "-a", "--binary", "--textconv", "--ext-diff"]) && !matches!(sub, "blame" | "archive" | "cat-file");
            let out = || {
                let files = closed.files(&root);
                let all = if files.is_empty() { closed.patterns.iter().map(|p| PathBuf::from(stem(&p.text).0)).collect() } else { files.to_vec() };
                all.iter().all(|f| barred(f))
            };
            let shown = || !out() && kept_by_git(&root, closed, !matches!(sub, "diff" | "difftool"));
            matches!(sub, "show" | "cat-file") && rest.iter().any(object)
                || shows_text && (sub == "cat-file" || !only_names(r)) && (lines || rest.iter().any(|w| named(w)))
                || (off || bare) && shows_text && shown()
                || sub == "cat-file" && starts(&["--batch"]) && there()
                || shows_text && !only_names(r) && shown_again(&root, closed) && shown()
        }
        // Under another name it would be open.
        "mv" => rest.split_last().is_some_and(|(to, from)| from.iter().any(|w| named(w)) && !named(to)),
        "grep" => {
            let at = r.args.iter().position(|a| a.text == "grep").map_or(0, |i| i + 1);
            let paths = searched("grep", &r.args[at..]);
            let paths: Vec<&str> = paths.iter().map(|w| w.text.as_str()).filter(|p| !p.starts_with(":!") && !p.starts_with(":^") && !p.starts_with(":(")).collect();
            if paths.iter().any(|w| named(w)) {
                return true;
            }
            // Only tracked files are searched. Below a folder, only its own.
            let places: Vec<PathBuf> = paths.iter().map(|w| folder.join(w)).filter(|p| p.exists()).collect();
            let everything = has(&["--no-index", "--untracked", "--no-exclude-standard"]) || paths.iter().any(|w| !folder.join(w).exists() && !w.contains(['*', '?']));
            let inside = |f: &Path| path_is_within(&root, f) && (places.is_empty() || places.iter().any(|p| path_is_within(p, f))) && !barred(f);
            let globs: Vec<&&str> = paths.iter().filter(|p| p.contains(['*', '?'])).collect();
            let asked = |f: &Path| globs.is_empty() || !places.is_empty() || globs.iter().any(|g| fits(g, &below(f, folder)));
            let files = closed.files(&root);
            files.iter().any(|f| inside(f) && asked(f)) && (everything || there())
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "closed_tests.rs"]
mod tests;
