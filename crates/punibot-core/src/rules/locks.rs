//! Files the rules keep closed, held by Windows itself while a command runs.
//!
//! A file that is held open for reading, shared for reading only, cannot be
//! written, replaced, renamed or deleted by anybody, nor can a folder above it
//! be moved: not by a shell, Python, Node or a program nobody here has read.
//! Shared for reading and writing it can only not be deleted.
//!
//! What does not exist yet cannot be held: new files in a closed place are
//! put aside afterwards, never deleted. And where "nothing is deleted" the
//! files are not held at all, or they could not be renamed or replaced by
//! those who may: what is gone afterwards comes back.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use super::checks::{Check, Item};
use super::reach::{norm_path, Home, Meets, Target};
use super::text::truncate_chars;
use super::{Kind, Rule, Violation};
use crate::coding::command_risk::BUILD_DIRS;
use crate::coding::project::git_root;
use crate::proc::Diary;
use crate::tools::ignore::Ignore;
use crate::workspaces::clean_win_path_str;

/// Files held or remembered for one command at most.
const MOST: usize = 3_000;
/// How long looking for them may take, and how long opening them: a virus
/// scanner takes its time over every file it has not seen yet.
const LONGEST: Duration = Duration::from_millis(300);
/// ... in a folder outside the project the command works in.
const LONGEST_ELSEWHERE: Duration = Duration::from_millis(150);
const LONGEST_OPENING: Duration = Duration::from_millis(1_000);
/// A project with fewer files than this is looked at to its end, also on a PC
/// that is busy: that may take so many times as long.
const SMALL: usize = 4_000;
const PATIENCE: u32 = 10;
/// For how long a look at the project counts; one that was cut short: the next
/// one would be, too.
const FRESH: Duration = Duration::from_secs(3);
const LARGE: Duration = Duration::from_secs(60);
/// Text kept in memory to give files back: of one file, of one a rule names,
/// and of all.
const MOST_OF_ONE: u64 = 1_000_000;
const MOST_OF_NAMED: u64 = 20_000_000;
const MOST_OF_ALL: usize = 64_000_000;
/// ... and for how long after it was last needed.
const KEPT_FOR: Duration = Duration::from_secs(180);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A path as it is compared: `c:/x/y.txt`.
fn key(path: &Path) -> String {
    clean_win_path_str(&path.to_string_lossy()).replace('\\', "/").trim_end_matches('/').to_lowercase()
}

// ------------------------------------------------------------ what is closed

/// A path pattern of a rule, as far as it says where to look. Which files it
/// speaks of is [`Target`]'s to tell, here as when a command is read.
#[derive(Debug, Clone, PartialEq)]
struct Pattern {
    /// As the owner wrote it.
    text: String,
    /// The same in small letters, with slashes, without `/**` behind it.
    raw: String,
    absolute: bool,
    /// `…/**`: everything below.
    below: bool,
}

fn lies_in(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|r| r.starts_with('/'))
}

impl Pattern {
    fn new(text: &str) -> Self {
        let mut raw = text.trim().replace('\\', "/").to_lowercase();
        let mut below = false;
        while let Some(short) = ["/**", "/*", "/"].iter().find_map(|e| raw.strip_suffix(e)) {
            raw = short.to_string();
            below = true;
        }
        let raw = raw.trim_start_matches("./").to_string();
        Self { text: text.trim().to_string(), absolute: raw.starts_with('/') || raw.as_bytes().get(1) == Some(&b':'), raw, below }
    }

    /// `*`: everything there is.
    fn is_all(&self) -> bool {
        self.raw.chars().all(|c| c == '*')
    }

    /// Whether it may name a folder: then new files in it are closed as well.
    fn may_be_folder(&self, project: &Path) -> bool {
        let is_dir = || if self.absolute { Path::new(&self.raw).is_dir() } else { project.join(&self.raw).is_dir() };
        self.below || !self.raw.contains(['*', '?']) && (!self.raw.rsplit('/').next().unwrap_or("").contains('.') || is_dir())
    }

    /// Whether it names what builds make: `dist/**`.
    fn is_output(&self) -> bool {
        self.raw.split('/').any(|d| BUILD_DIRS.contains(&d))
    }

    /// Where an absolute pattern begins to look.
    fn root(&self) -> Option<PathBuf> {
        let text = &self.raw;
        let end = text.find(['*', '?']).map_or(text.len(), |i| text[..i].rfind('/').unwrap_or(0));
        self.absolute.then(|| PathBuf::from(text[..end].replace('/', "\\"))).filter(|p| p.components().count() > 2)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum How {
    /// Not written, moved or deleted.
    Write,
    /// Not deleted or moved.
    Delete,
    /// Only what the patterns name is changed.
    Outside,
    /// No new files.
    Create,
    /// Nothing at all is deleted.
    Gone,
}

/// What a rule keeps closed.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Closed {
    how: How,
    patterns: Vec<Pattern>,
    rule: String,
    said: String,
    /// The owner wants to be asked before.
    ask: bool,
    /// Only what cannot be had again: "Không xoá dữ liệu."
    data: bool,
}

/// What of the rules is about files a command changes. `asks`: what the owner
/// still wants to be asked about, with the number of its rule.
pub(super) fn closed(rules: &[Rule], asks: &[(usize, Item)]) -> Vec<Closed> {
    let own: Vec<(usize, Item)> = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().map(move |it| (i, it))).filter(|(_, it)| !matches!(it.check, Check::Ask(_))).collect();
    closed_by(rules, own.iter().chain(asks))
}

/// What these items close, each with the number of its rule.
pub(super) fn closed_by<'i>(rules: &[Rule], items: impl IntoIterator<Item = &'i (usize, Item)>) -> Vec<Closed> {
    let mut out = Vec::new();
    // (What holds only when a topic is talked about says nothing of commands.)
    for (i, item) in items.into_iter().filter(|(_, it)| it.when.is_empty()) {
        let (check, ask) = match &item.check {
            Check::Ask(inner) => (&**inner, true),
            c => (c, false),
        };
        let data = matches!(check, Check::Delete(p) if p == super::checks::DATA);
        let mut add = |how: How, patterns: Vec<Pattern>| out.push(Closed { how, patterns, rule: rules[*i].label(i + 1), said: item.line.clone(), ask, data });
        match check {
            Check::Edit(p) if p == "*" => add(How::Outside, Vec::new()),
            Check::Edit(p) => add(How::Write, vec![Pattern::new(p)]),
            // (What lies elsewhere on the disk cannot all be held.)
            Check::OnlyEdit(list) if list.iter().all(|p| p == super::checks::HERE) => {}
            Check::OnlyEdit(list) => add(How::Outside, list.iter().map(|p| Pattern::new(p)).collect()),
            Check::Delete(p) if p == "*" || p == super::checks::DATA => add(How::Gone, Vec::new()),
            // (What a program does to a folder by itself shows in the files.)
            Check::Delete(p) if p == "*/" => {}
            Check::Delete(p) => add(How::Delete, vec![Pattern::new(p)]),
            Check::Move(p) if p != "*" => add(How::Delete, vec![Pattern::new(p)]),
            Check::Create(p) => add(How::Create, vec![Pattern::new(p)]),
            _ => {}
        }
    }
    out
}

impl Closed {
    /// Its patterns, as they are meant in this project.
    fn targets<'a>(&self, home: &'a Home) -> Vec<Target<'a>> {
        self.patterns.iter().map(|p| Target::new(&p.text, &self.said, home)).collect()
    }

    /// Whether a file that is there may not be changed or deleted.
    fn covers(&self, its: &[Target], f: &Seen) -> bool {
        match self.how {
            // (What "test files" are is a guess: what Git ignores is none.)
            How::Write | How::Delete => its[0].meets_text(&f.key) != Meets::No && !(its[0].by_kind && f.ignored),
            How::Outside => f.at > 0 && (!f.ignored || f.is_ignored_work(self.patterns.is_empty())) && !its.iter().any(|t| t.opens(&f.path)),
            How::Create | How::Gone => false,
        }
    }

    /// Whether a new file may not be there.
    fn closes_new(&self, its: &[Target], f: &Seen) -> bool {
        match self.how {
            // In a folder it names, not only under such a name. (A rule about
            // "tests" or "existing" files leaves room for more of them.)
            How::Write => !its[0].spares_new && its[0].meets_text(&f.key) != Meets::No && f.key.rsplit_once('/').is_some_and(|(dir, _)| its[0].meets_text(dir) != Meets::No),
            How::Create if self.is_all() => f.at > 0 && !f.ignored,
            How::Create => its[0].meets_text(&f.key) != Meets::No,
            How::Outside => !self.leaves_new() && f.at > 0 && !f.ignored && !f.is_made() && !f.is_byproduct() && !its.iter().any(|t| t.opens(&f.path)),
            _ => false,
        }
    }

    fn is_all(&self) -> bool {
        self.patterns.first().is_some_and(Pattern::is_all)
    }

    /// The rule calls this very file by its name. (A lock file is what a
    /// package manager is there to write.)
    fn names(&self, f: &Seen) -> bool {
        let (name, ending) = f.short();
        let is = |p: &Pattern| !p.raw.contains(['*', '?']) && norm_path(&p.raw).rsplit('/').next() == Some(name);
        self.how == How::Write && ending != "lock" && !super::reach::is_lockfile(name) && !f.is_made() && self.patterns.iter().any(is)
    }

    /// The rule calls a folder by its name, and the file lies in it.
    fn names_folder_of(&self, f: &Seen) -> bool {
        let is = |p: &Pattern| !p.raw.is_empty() && !p.raw.contains(['*', '?']) && format!("/{}", f.key).contains(&format!("/{}/", norm_path(&p.raw).trim_start_matches("./").trim_matches('/')));
        self.how == How::Write && !f.is_made() && self.patterns.iter().any(is)
    }

    /// "Không sửa file nào": what is there stays as it is, and a new file is no
    /// edit of another one.
    fn leaves_new(&self) -> bool {
        self.how == How::Outside && self.patterns.is_empty() && !self.ask
    }

    /// No new files of a kind, or in a place: `*.exe`.
    fn is_kind(&self) -> bool {
        self.how == How::Create && !self.is_all()
    }

    /// Whether what the project's own scripts make falls under it, which is no
    /// work of the agent's (see `Call::runs_own_code`).
    pub(super) fn spares_output(&self) -> bool {
        self.how == How::Write && self.patterns.iter().any(Pattern::is_output) || self.how == How::Create && self.is_all() || self.how == How::Outside
    }

    fn says(&self) -> String {
        truncate_chars(self.said.trim(), 200)
    }

    fn violation(&self, problem: String, fix: &str) -> Violation {
        let fix = if self.ask { "do that in a command or an edit of its own that names the file, so that the owner can be asked first" } else { fix };
        Violation { rule: self.rule.clone(), said: self.said.clone(), problem, fix: fix.to_string(), quote: String::new(), kind: if self.ask { Kind::Other } else { Kind::Words } }
    }
}

// ----------------------------------------------------------- looking for them

/// A file as a look at the project found it.
#[derive(Debug, Clone)]
struct Seen {
    path: PathBuf,
    key: String,
    /// Where the part inside the project begins in `key`; 0: it lies elsewhere.
    at: usize,
    size: u64,
    time: Option<SystemTime>,
    /// Git ignores it: made by a program, or meant for this PC only.
    ignored: bool,
    /// ... with the whole folder it lies in.
    deep: bool,
    /// It lies in the cloud: reading it would fetch it.
    away: bool,
}

impl Seen {
    fn new(path: PathBuf, key: String, at: usize, meta: &fs::Metadata, ignored: bool, deep: bool) -> Self {
        #[cfg(windows)]
        let away = {
            use std::os::windows::fs::MetadataExt;
            // Offline, recall on open, recall on data access.
            meta.file_attributes() & (0x1000 | 0x0004_0000 | 0x0040_0000) != 0
        };
        #[cfg(not(windows))]
        let away = false;
        Self { path, key, at, size: meta.len(), time: meta.modified().ok(), ignored, deep, away }
    }

    /// Its name and its ending, in small letters.
    fn short(&self) -> (&str, &str) {
        let name = self.key.rsplit('/').next().unwrap_or("");
        (name, name.rsplit_once('.').map_or("", |(_, e)| e))
    }

    /// Whether something is lost when it goes. Of what Git ignores that are the
    /// things nobody makes again: uploads, a database, `.env`; not what
    /// programs leave behind and write anew.
    fn is_of_worth(&self) -> bool {
        let (name, ending) = self.short();
        let kept = || self.dirs().any(|d| KEEPING.contains(&d) || PRIVATE.contains(&d));
        // Notes, keys and scripts somebody has put there; not what a tool keeps
        // in a folder of its own (`.nx/cache/5f2…`).
        let own = || matches!(ending, "" | "txt" | "py" | "js" | "ts" | "sh" | "ps1" | "bat" | "html") && !self.dirs().any(|d| d.starts_with('.'));
        self.at > 0 && !self.is_made() && !comes_and_goes(name, ending) && (!self.ignored || !is_leftover(name, ending) && (!self.deep || is_keepsake(name, ending) || kept() || own()))
    }

    /// The folders it lies in, from the project on.
    fn dirs(&self) -> impl Iterator<Item = &str> {
        self.inner().and_then(|p| p.rsplit_once('/')).map_or("", |(d, _)| d).split('/')
    }

    /// What Git ignores by its own name and is work all the same: settings,
    /// which are changed like any other file. A document may be what the
    /// project's program puts out: it only counts where nothing at all may be
    /// changed (`all`). What a program writes while it runs (its database, its
    /// caches) never does.
    fn is_ignored_work(&self, all: bool) -> bool {
        let (name, ending) = self.short();
        if !self.ignored || self.is_made() {
            return false;
        }
        if self.deep {
            // In a folder Git ignores as a whole: settings and keys, and the
            // documents of one that people keep for themselves.
            let private = || self.dirs().any(|d| PRIVATE.contains(&d)) && (ending == "json" || ending == "txt" || is_keepsake(name, ending));
            return !self.is_byproduct() && (is_setting(name, ending) || private());
        }
        is_setting(name, ending) || all && !self.is_byproduct()
    }

    /// What tests, tools and running programs write beside the code: reports,
    /// a database, what they need to know of themselves.
    fn is_byproduct(&self) -> bool {
        const FOLDERS: &[&str] = &["test-results", "testresults", "playwright-report", "test-reports", "allure-results", "allure-report", "mochawesome-report", "lcov-report", "screenshots", "videos", "__snapshots__", "storybook-static"];
        const FILES: &[&str] = &["coverage.xml", "coverage.json", "junit.xml", "report.xml", "lcov.info", "test-results.xml", "cobertura.xml", "next-env.d.ts", "expo-env.d.ts", "auto-imports.d.ts", "components.d.ts", ".pnp.cjs", ".pnp.loader.mjs", ".terraform.lock.hcl"];
        // Folders with a dot in front are a tool's own, but for these.
        const WORK: &[&str] = &[".github", ".gitlab", ".circleci", ".vscode", ".idea", ".devcontainer", ".claude", ".cursor", ".codex", ".gemini", ".punibot"];
        let (name, ending) = self.short();
        is_leftover(name, ending)
            || database_of(name).is_some()
            || matches!(ending, "snap" | "db" | "db3" | "sqlite" | "sqlite3" | "s3db" | "rdb" | "aof" | "out" | "prof" | "pprof" | "lcov")
            || FILES.contains(&name)
            || self.dirs().any(|d| FOLDERS.contains(&d) || d.ends_with(".egg-info") || d.starts_with('.') && !WORK.contains(&d))
    }

    fn inner(&self) -> Option<&str> {
        (self.at > 0).then(|| &self.key[self.at..])
    }

    fn name(&self) -> String {
        clean_win_path_str(&self.path.to_string_lossy()).chars().skip(self.key[..self.at].chars().count()).collect::<String>().replace('\\', "/")
    }

    /// It lies in a folder of build output.
    fn is_made(&self) -> bool {
        self.inner().is_some_and(|p| p.rsplit_once('/').is_some_and(|(dirs, _)| dirs.split('/').any(|d| BUILD_DIRS.contains(&d))))
    }
}

/// Folders Git ignores because they are nobody else's business. No program of
/// the project writes there.
const PRIVATE: &[&str] = &[
    "private", "secret", "secrets", "credentials", "keys", "certs", "rieng", "riêng", "notes", "ghichu", "ghi chú", "documents", "tailieu", "tài liệu", "hoso", "hồ sơ", "hopdong", "hợp đồng", "hoadon", "hoá đơn", "hóa đơn", "ketoan", "kế toán", "khach", "khachhang", "khách hàng", "invoices", "backup", "backups",
];
/// Folders Git ignores because of what people keep in them.
const KEEPING: &[&str] = &["data", "db", "database", "upload", "uploads", "storage", "backup", "backups", "media", "files", "documents", "docs", "private", "secret", "secrets", "config", "invoices", "khach", "khachhang", "dulieu", "hoadon", "ketoan"];

fn is_setting(name: &str, ending: &str) -> bool {
    // (A `.json` may be anything a program keeps for itself.)
    let named = || ending == "json" && ["config", "setting", "secret", "credential", "account"].iter().any(|w| name.contains(w));
    name.starts_with(".env") || matches!(ending, "env" | "ini" | "cfg" | "conf" | "toml" | "yaml" | "yml" | "properties" | "pem" | "key" | "pfx" | "p12" | "crt") || named()
}

/// Files that say that a program works with another one, or is running: it
/// takes them away by itself.
fn comes_and_goes(name: &str, ending: &str) -> bool {
    name.starts_with("~$") || name.starts_with(".~lock") || matches!(ending, "pid" | "lck" | "laccdb" | "ldb" | "swp" | "swo" | "tmp" | "temp" | "crdownload" | "part")
}

/// The database SQLite keeps `name` beside: `shop.db-wal` holds what was
/// written last and is not in `shop.db` yet.
fn database_of(name: &str) -> Option<&str> {
    ["-wal", "-shm", "-journal"].iter().find_map(|e| name.strip_suffix(e)).filter(|d| !d.is_empty())
}

/// [`is_leftover`] by a path, and the folders tests and tools fill.
pub(super) fn is_left_behind(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ending = name.rsplit_once('.').map_or("", |(_, e)| e);
    // `node thu.js; rm thu.js`: a script made within the last hour, to try a
    // thing, is nobody's data yet.
    let fresh = || fs::metadata(path).and_then(|m| m.created()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a < Duration::from_secs(3_600));
    if matches!(ending, "js" | "mjs" | "cjs" | "ts" | "py" | "sh" | "ps1" | "bat" | "cmd" | "rb" | "php" | "pl") && fresh() {
        return true;
    }
    // (A database is data, whatever it is called.)
    is_leftover(&name, ending) && !matches!(ending, "db" | "sqlite" | "sqlite3")
        || path.components().any(|c| {
            let c = c.as_os_str().to_string_lossy().to_lowercase();
            matches!(c.as_str(), "test-results" | "playwright-report" | "coverage" | ".nyc_output" | "logs" | ".eggs" | ".ipynb_checkpoints") || c.ends_with(".egg-info") || c.ends_with("_cache") && c.starts_with('.')
        })
}

/// The rules of which more files are closed than can be held: there only what
/// is read in a command protects them.
static TOO_MANY: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// `said`: the owner's line.
pub(super) fn has_too_many(said: &str) -> bool {
    lock(&TOO_MANY).contains(said)
}

/// What programs leave behind, and make again without being asked.
fn is_leftover(name: &str, ending: &str) -> bool {
    matches!(
        ending,
        "log" | "tmp" | "temp" | "pid" | "sock" | "lock" | "lck" | "swp" | "swo" | "pyc" | "pyo" | "cache" | "eslintcache" | "tsbuildinfo" | "o" | "obj" | "class" | "pdb" | "ilk" | "exp" | "gcda" | "gcno" | "profraw" | "stackdump" | "dmp" | "crdownload" | "part"
    ) || name.ends_with('~')
        || [".coverage", "npm-debug", "yarn-error", "~$", ".~lock"].iter().any(|b| name.starts_with(b))
        || matches!(ending, "db" | "sqlite" | "sqlite3") && name.contains("test")
        || matches!(name, "thumbs.db" | "desktop.ini" | ".ds_store")
}

/// What people put into a folder Git ignores as a whole (`uploads/`, `data/`),
/// and what cannot be had again.
fn is_keepsake(name: &str, ending: &str) -> bool {
    is_setting(name, ending)
        || matches!(
            ending,
            "xlsx" | "xls" | "xlsm" | "csv" | "docx" | "doc" | "pptx" | "ppt" | "pdf" | "odt" | "ods" | "rtf" | "md" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "bmp" | "tif" | "tiff" | "svg" | "psd" | "ai" | "mp3" | "wav" | "m4a" | "ogg" | "flac" | "mp4" | "mov" | "mkv" | "avi" | "webm" | "zip"
                | "rar" | "7z" | "db" | "db3" | "sqlite" | "sqlite3" | "s3db" | "mdb" | "accdb" | "sql" | "bak"
        )
}

/// What one look found.
#[derive(Default)]
struct Look {
    /// To be held, each with the number of what closes it.
    held: Vec<(Seen, usize)>,
    /// To be compared afterwards.
    files: HashMap<String, Seen>,
    folders: HashSet<String>,
    /// Every file there is, and folders nobody looked into: what is among them
    /// later is not new.
    all: HashSet<String>,
    /// The names among them that have capitals, as they are written.
    written: HashMap<String, String>,
    skipped: HashSet<String>,
    /// The time was enough.
    complete: bool,
    /// Repositories, and how long Git's log of each is.
    logs: HashMap<String, u64>,
    /// Closed places with more files than can be watched.
    more: Vec<usize>,
    /// ... where at least those Git knows are.
    partly: Vec<usize>,
}

impl Look {
    /// Thousands of uploads must not cost the project's own files their guard.
    fn leave_out_ignored(&mut self, closed: &[Closed]) {
        let gone = closed.iter().position(|c| c.how == How::Gone);
        if let Some(g) = gone.filter(|_| self.files.len() > MOST && self.files.values().any(|f| f.ignored)) {
            self.files.retain(|_, f| !f.ignored);
            self.partly.push(g);
        }
    }
}

/// Folders of generated files nobody means who writes `*.json`.
const HEAVY: &[&str] = &[
    ".git", "node_modules", "target", "dist", "coverage", "htmlcov", "__pycache__", ".venv", "venv", ".tox", ".gradle", ".next", ".nuxt", ".svelte-kit", ".turbo", ".parcel-cache", ".cache", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".vite",
];
/// Where PUNI keeps its own things in the agent's workspace: it writes there
/// at any time.
const OURS: &[&str] = &["memory", "cron", "triggers", "plans", "heartbeat.md", "user.md", "soul.md", "agents.md"];

struct Looker<'a> {
    closed: &'a [Closed],
    /// The patterns of each, see [`Closed::targets`].
    targets: Vec<Vec<Target<'a>>>,
    project: String,
    workspace: String,
    /// Names of folders the patterns speak of.
    named: Vec<String>,
    /// Files are compared afterwards: new ones, or those that are gone.
    new: bool,
    gone: bool,
    /// It matters which files Git ignores.
    minds: bool,
    began: Instant,
    longest: Duration,
    found: Look,
}

/// What lies in a folder: the names in small letters, and what Windows says of
/// each (nothing: it went away meanwhile).
fn entries(dir: &Path) -> std::io::Result<Vec<std::io::Result<(String, PathBuf, Option<fs::Metadata>)>>> {
    Ok(fs::read_dir(dir)?.map(|e| e.map(|e| (e.file_name().to_string_lossy().to_lowercase(), e.path(), e.metadata().ok()))).collect())
}

impl Looker<'_> {
    fn until(&self) -> Instant {
        self.began + if self.found.all.len() < SMALL { self.longest * PATIENCE } else { self.longest }
    }

    /// `false`: the time is up, or not everything could be read.
    fn walk(&mut self, root: &Path) -> bool {
        let mut ignore = Ignore::for_walk(root);
        let repo = git_root(root).is_some();
        self.found.folders.insert(key(root));
        let mut level = vec![(root.to_path_buf(), false)];
        while !level.is_empty() {
            // Opening a folder takes most of the time, for a virus scanner looks
            // at each: so those of one depth are read side by side.
            let read = side_by_side(&level, 4, self.until(), |(dir, _)| entries(dir));
            let mut below = Vec::new();
            for ((dir, hidden), found) in level.into_iter().zip(read) {
                let Some(found) = found else { return false };
                let base = key(&dir);
                let Ok(found) = found else {
                    self.found.skipped.insert(base);
                    continue;
                };
                if dir != root && found.iter().flatten().any(|(n, _, _)| n == ".gitignore" || n == ".ignore") {
                    ignore.enter(&dir);
                }
                for e in found {
                    let Ok((low, path, meta)) = e else { return false };
                    let full = format!("{base}/{low}");
                    let Some(meta) = meta else {
                        self.found.all.insert(full);
                        continue;
                    };
                    let named = || self.named.contains(&low);
                    if low == ".git" && dir != root {
                        self.found.logs.insert(base.clone(), log_of(&dir).1);
                    }
                    if base == self.workspace && OURS.contains(&low.as_str()) && !named() || meta.is_symlink() {
                        continue;
                    }
                    let ignored = hidden || (self.minds || meta.is_dir() && BUILD_DIRS.contains(&low.as_str())) && ignore.ignored(&path, meta.is_dir());
                    if meta.is_dir() {
                        // (`bin` or `build` may well hold sources, when Git keeps them.)
                        let made = HEAVY.contains(&low.as_str()) || BUILD_DIRS.contains(&low.as_str()) && (ignored || !repo);
                        if !made || named() {
                            self.found.folders.insert(full);
                            below.push((path, ignored));
                        } else {
                            self.found.skipped.insert(full);
                        }
                        continue;
                    }
                    let at = if lies_in(&full, &self.project) { self.project.len() + 1 } else { 0 };
                    self.take(Seen::new(path, full, at, &meta, ignored, hidden));
                }
            }
            level = below;
        }
        true
    }

    fn take(&mut self, f: Seen) {
        self.found.all.insert(f.key.clone());
        if let Some(n) = f.path.file_name().and_then(|n| n.to_str()).filter(|n| self.new && !f.key.ends_with(n)) {
            self.found.written.insert(f.key.clone(), n.to_string());
        }
        // The strictest one counts.
        let by = |how: How| self.closed.iter().enumerate().find(|(i, c)| c.how == how && c.covers(&self.targets[*i], &f)).map(|(i, _)| i);
        if let Some(i) = by(How::Write).or_else(|| by(How::Outside)).or_else(|| by(How::Delete)) {
            // (Enough to know that there are too many.)
            if self.found.held.len() < 2 * MOST {
                self.found.held.push((f.clone(), i));
            }
        }
        if self.gone && f.is_of_worth() || self.new && self.closed.iter().enumerate().any(|(i, c)| c.closes_new(&self.targets[i], &f)) {
            self.found.files.insert(f.key.clone(), f);
        }
    }
}

/// Looks at `folder`: the chat's own, `home`, or another one a command works
/// in. `all`: also where absolute patterns point.
fn look_in(closed: &[Closed], home: &Home, folder: &Path, workspace: &Path, manner: Manner, longest: Duration, all: bool) -> Look {
    let patterns = || closed.iter().flat_map(|c| &c.patterns);
    let targets: Vec<Vec<Target>> = closed.iter().map(|c| c.targets(home)).collect();
    let guessed = targets.iter().flatten().any(|t| t.by_kind);
    let mut l = Looker {
        closed,
        targets,
        project: key(folder),
        workspace: key(workspace),
        named: patterns().flat_map(|p| p.raw.split('/')).filter(|s| !s.is_empty() && !s.contains(['*', '?'])).map(str::to_string).collect(),
        new: closed.iter().any(|c| matches!(c.how, How::Write | How::Create | How::Outside)),
        gone: closed.iter().any(|c| c.how == How::Gone),
        minds: guessed || manner.free || closed.iter().any(|c| matches!(c.how, How::Outside | How::Gone) || c.how == How::Create && c.is_all()),
        began: Instant::now(),
        longest,
        found: Look::default(),
    };
    if let Some(root) = git_root(folder) {
        l.found.logs.insert(key(&root), log_of(&root).1);
    }
    let mut whole = true;
    if closed.iter().any(|c| c.patterns.iter().any(|p| !p.absolute) || matches!(c.how, How::Outside | How::Gone)) {
        whole = l.walk(folder);
    }
    // A drive as a whole is too much to look at, and a server that is away
    // would hold everything up.
    let mut out_of_reach: Vec<usize> = Vec::new();
    for (i, p) in closed.iter().enumerate().flat_map(|(i, c)| c.patterns.iter().filter(|p| all && p.absolute).map(move |p| (i, p))) {
        let Some(root) = p.root().filter(|r| !is_remote(r)) else {
            out_of_reach.push(i);
            continue;
        };
        let k = key(&root);
        if l.found.folders.contains(&k) || l.found.all.contains(&k) {
            continue;
        }
        match fs::metadata(&root) {
            Ok(m) if m.is_dir() => whole &= l.walk(&root),
            Ok(m) => l.take(Seen::new(root, k, 0, &m, false, false)),
            // It is not there, or cannot be reached now (a drive that is off).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && root.parent().is_some_and(Path::is_dir) => {}
            Err(_) => {
                l.found.skipped.insert(k);
            }
        }
    }
    let mut out = l.found;
    out.leave_out_ignored(closed);
    // One that closes more than can be held holds none of them: half of them
    // would only confuse.
    let mut count = vec![0usize; closed.len()];
    out.held.iter().for_each(|(_, i)| count[*i] += 1);
    let full: Vec<usize> = (0..closed.len()).filter(|i| count[*i] > MOST || !whole && matches!(closed[*i].how, How::Outside | How::Gone) || closed[*i].how == How::Gone && out.files.len() > MOST).collect();
    out.held.retain(|(_, i)| !full.contains(i));
    out.held.truncate(MOST);
    out.more = if whole { full.into_iter().chain(out_of_reach).collect() } else { (0..closed.len()).collect() };
    out.complete = whole;
    out
}

#[cfg(windows)]
pub(super) fn is_remote(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    /// DRIVE_REMOTE
    const REMOTE: u32 = 4;
    match path.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => unsafe { GetDriveTypeW([d as u16, b':' as u16, b'\\' as u16, 0].as_ptr()) == REMOTE },
            _ => true,
        },
        _ => false,
    }
}

#[cfg(not(windows))]
pub(super) fn is_remote(_path: &Path) -> bool {
    false
}

/// The files of `now` that were not there `before`. None when one of the looks
/// was cut short: then nobody can tell.
fn new_files<'a>(before: &Look, now: &'a Look) -> Vec<&'a Seen> {
    if !before.complete || !now.complete {
        return Vec::new();
    }
    let known = |k: &str| before.all.contains(k) || k.match_indices('/').any(|(i, _)| before.skipped.contains(&k[..i]));
    let mut new: Vec<&Seen> = now.files.values().filter(|f| !known(&f.key)).collect();
    new.sort_by(|a, b| a.key.cmp(&b.key));
    new
}

// --------------------------------------------------------- what Git did itself

/// Git's log of what its branch stood on, and how long it is now.
fn log_of(root: &Path) -> (PathBuf, u64) {
    let dot = root.join(".git");
    // A worktree or a submodule: ".git" says where its folder is.
    let dir = fs::read_to_string(&dot).ok().and_then(|t| t.trim().strip_prefix("gitdir:").map(|p| root.join(p.trim()))).unwrap_or(dot);
    let log = dir.join("logs").join("HEAD");
    let size = fs::metadata(&log).map_or(0, |m| m.len());
    (log, size)
}

/// What Git answers in a repository's folder; nothing when it refuses.
fn ask_git(root: &Path, args: &[&str]) -> String {
    let mut cmd = std::process::Command::new("git");
    crate::proc::hide_std(&mut cmd).arg("-C").arg(root).args(["-c", "core.fsmonitor=false"]).args(args).stdin(std::process::Stdio::null());
    cmd.output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// The files it names (with `-z`), as [`key`]s.
fn listed_by_git(root: &Path, args: &[&str]) -> HashSet<String> {
    let base = key(root);
    ask_git(root, args).split('\0').filter(|n| !n.is_empty()).map(|n| format!("{base}/{}", n.to_lowercase())).collect()
}

/// The files that are not as they were committed last.
fn uncommitted(root: &Path) -> HashSet<String> {
    listed_by_git(root, &["diff", "--name-only", "-z", "--no-renames", "HEAD"])
}

/// The files in the newest stash, when it was made since `began`.
fn new_stash(root: &Path, began: SystemTime) -> HashSet<String> {
    let made = ask_git(root, &["log", "-g", "-1", "--format=%ct", "refs/stash", "--"]).trim().parse::<u64>().ok();
    // (Git counts whole seconds.)
    if !made.is_some_and(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s + 1) >= began) {
        return HashSet::new();
    }
    listed_by_git(root, &["stash", "show", "--include-untracked", "--name-only", "-z", "--no-renames"])
}

/// What Git did to the files in a repository's folder, as [`key`]s.
#[derive(Default)]
struct Moved {
    /// It brought them, changed them or took them away: another branch, what
    /// others wrote.
    theirs: HashSet<String>,
    /// The command committed them itself: that is its own doing.
    ours: HashSet<String>,
}

/// ... since its log was `from` bytes long.
fn by_git(root: &Path, from: u64) -> Moved {
    /// The tree without files, for a repository that has just begun.
    const EMPTY: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let log = fs::read(log_of(root).0).unwrap_or_default();
    let new = String::from_utf8_lossy(log.get(from as usize..).unwrap_or(&[])).into_owned();
    let steps: Vec<(&str, &str, &str)> = new
        .lines()
        .filter_map(|l| {
            let (head, what) = l.split_once('\t').unwrap_or((l, ""));
            let mut ids = head.split(' ').map(|id| if id.bytes().all(|b| b == b'0') { EMPTY } else { id }).filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()));
            Some((ids.next()?, ids.next()?, what))
        })
        .collect();
    let between = |was: &str, is: &str, kinds: &str| if was == is { HashSet::new() } else { listed_by_git(root, &["diff-tree", "-r", "-z", "--no-renames", "--name-only", kinds, was, is]) };
    let (Some(first), Some(last)) = (steps.first(), steps.last()) else { return Moved::default() };
    let mut out = Moved { theirs: between(first.0, last.1, "--diff-filter=ACDMRT"), ..Default::default() };
    // (A merge that is committed brings what others wrote.)
    // What `git am` commits is a patch somebody gave it.
    for (was, is, _) in steps.iter().filter(|(_, _, what)| what.starts_with("commit") && !what.starts_with("commit (merge)") || what.starts_with("am")).take(20) {
        let gone = between(was, is, "--diff-filter=D");
        out.ours.extend(between(was, is, "--diff-filter=ACMRT"));
        out.theirs.retain(|p| !out.ours.contains(p) && !gone.contains(p));
    }
    out
}

/// What Git has to say about files of any repository, asked once for each.
struct Git<'a> {
    before: &'a HashMap<String, u64>,
    began: SystemTime,
    done: HashMap<PathBuf, Moved>,
    changed: HashMap<PathBuf, HashSet<String>>,
    stashed: HashMap<PathBuf, HashSet<String>>,
}

impl<'a> Git<'a> {
    fn new(before: &'a HashMap<String, u64>, began: SystemTime) -> Self {
        Self { before, began, done: HashMap::new(), changed: HashMap::new(), stashed: HashMap::new() }
    }

    fn root(f: &Seen) -> Option<PathBuf> {
        f.path.parent().and_then(git_root)
    }

    fn moved(&mut self, f: &Seen) -> Option<&Moved> {
        let root = Self::root(f)?;
        let from = self.before.get(&key(&root)).copied().unwrap_or(0);
        Some(self.done.entry(root).or_insert_with_key(|r| by_git(r, from)))
    }

    /// What became of it is Git's own doing.
    fn did(&mut self, f: &Seen) -> bool {
        self.moved(f).is_some_and(|m| m.theirs.contains(&f.key))
    }

    /// The command committed it, but not to the branch that is checked out
    /// now: it is not here, and Git has it.
    fn has_it_elsewhere(&mut self, f: &Seen) -> bool {
        self.moved(f).is_some_and(|m| m.ours.contains(&f.key)) && !self.is_changed(f)
    }

    /// It is not as it was committed last.
    fn is_changed(&mut self, f: &Seen) -> bool {
        let Some(root) = Self::root(f) else { return false };
        self.changed.entry(root).or_insert_with_key(|r| uncommitted(r)).contains(&f.key)
    }

    /// The command laid it into the stash: nothing is lost.
    fn stashed(&mut self, f: &Seen) -> bool {
        let Some(root) = Self::root(f) else { return false };
        let began = self.began;
        self.stashed.entry(root).or_insert_with_key(|r| new_stash(r, began)).contains(&f.key)
    }

    /// A file Git changed as well, and which is not as it is in the branch that
    /// is checked out now: it becomes that again, and what was made of it goes
    /// to `aside`.
    fn put_right(&mut self, f: &Seen, aside: &Path) -> bool {
        if !self.is_changed(f) || f.path.exists() && copy_to(&f.path, aside).is_none() {
            return false;
        }
        let Some((root, inner)) = Self::root(f).and_then(|r| f.path.strip_prefix(&r).map(Path::to_path_buf).ok().map(|i| (r, i))) else { return false };
        let mut cmd = std::process::Command::new("git");
        crate::proc::hide_std(&mut cmd).arg("-C").arg(&root).args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "checkout", "HEAD", "--"]).arg(inner).stdin(std::process::Stdio::null());
        cmd.output().is_ok_and(|o| o.status.success())
    }
}

// -------------------------------------------------------------- holding them

struct Slot {
    path: PathBuf,
    /// Others may write it, but not delete it.
    writable: bool,
    file: Option<File>,
    /// The owner's words that close it.
    said: Arc<str>,
    /// Commands it is let go for, see [`Lent`].
    lent: usize,
}

impl Slot {
    /// Holds it again, unless another command still needs it.
    fn again(&mut self) {
        if self.file.is_none() && self.lent == 0 {
            self.file = hold(&self.path, self.writable);
        }
    }
}

/// Files held for one command.
#[derive(Default)]
pub(super) struct Held {
    slots: Mutex<HashMap<String, Slot>>,
    /// The same for the files that hold the rules: they are let go first.
    rules: Mutex<HashMap<String, Slot>>,
    /// Files PUNI itself wrote or deleted meanwhile. That was allowed, so the
    /// command has not done it.
    by_right: Mutex<HashSet<String>>,
    /// What the owner allowed another command to do meanwhile, see [`waive`].
    waived: Mutex<Vec<Closed>>,
}

static LIVE: Mutex<Vec<Weak<Held>>> = Mutex::new(Vec::new());
/// Files PUNI itself is writing at this moment.
static WRITING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Opens a file so that others may only read it. The owner's own programs
/// come first: one that is open for writing elsewhere is left alone.
fn hold(path: &Path, writable: bool) -> Option<File> {
    /// A file that lies in the cloud stays there.
    const NO_RECALL: u32 = 0x0010_0000;
    open(path, if writable { 3 } else { 1 }, NO_RECALL)
}

/// Opens a file for reading; `share`: what others may do meanwhile (1 read,
/// 2 write, 4 delete).
fn open(path: &Path, share: u32, flags: u32) -> Option<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().read(true).share_mode(share).custom_flags(flags).open(path).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (path, share, flags);
        None
    }
}

impl Held {
    fn add(&self, to: &Mutex<HashMap<String, Slot>>, path: &Path, writable: bool, said: &Arc<str>) -> bool {
        let k = key(path);
        if lock(&WRITING).contains(&k) {
            return false;
        }
        let file = hold(path, writable);
        let mut held = file.is_some();
        let mut slots = lock(to);
        slots.insert(k.clone(), Slot { path: path.to_path_buf(), writable, file, said: said.clone(), lent: 0 });
        // PUNI began to write it at this very moment.
        if lock(&WRITING).contains(&k) {
            slots.remove(&k);
            held = false;
        }
        held
    }

    /// Whether a file the rule `said` keeps lies in this folder.
    pub(super) fn holds_below(&self, folder: &Path, said: &str) -> bool {
        let k = key(folder);
        lock(&self.slots).iter().any(|(f, s)| *s.said == *said && lies_in(f, &k))
    }

    fn drop_rules(&self) {
        lock(&self.rules).clear();
    }

    fn drop_all(&self) {
        self.drop_rules();
        lock(&self.slots).clear();
    }
}

/// The files of all commands that run now.
fn live() -> Vec<Arc<Held>> {
    let mut live = lock(&LIVE);
    live.retain(|h| h.strong_count() > 0);
    live.iter().filter_map(Weak::upgrade).collect()
}

/// The owner has just allowed a command to do what `closed` speaks of: what is
/// gone or changed afterwards is not undone by those that run beside it.
pub(super) fn waive(closed: &[Closed]) {
    for h in live().iter().filter(|_| !closed.is_empty()) {
        lock(&h.waived).extend_from_slice(closed);
    }
}

/// Files other commands hold, let go for as long as this lives. What a command
/// may change is not kept from it by the net of one that still runs in the
/// background: a checkout or an installation would be left half done.
struct Lent(Vec<(Arc<Held>, Vec<String>)>);

impl Lent {
    /// `may`: whether the command may change what these words of the owner
    /// close; `folders`: where it works, as [`key`]s.
    fn to(own: &Arc<Held>, folders: &[String], may: impl Fn(&str) -> bool) -> Self {
        let mut from = Vec::new();
        for h in live().into_iter().filter(|h| !Arc::ptr_eq(h, own)) {
            let mut its = Vec::new();
            for (k, s) in lock(&h.slots).iter_mut().filter(|(k, s)| may(&s.said) && folders.iter().any(|f| lies_in(k, f))) {
                s.file = None;
                s.lent += 1;
                its.push(k.clone());
            }
            if !its.is_empty() {
                from.push((h, its));
            }
        }
        Self(from)
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        for (h, its) in &self.0 {
            let mut slots = lock(&h.slots);
            for k in its {
                if let Some(s) = slots.get_mut(k) {
                    s.lent = s.lent.saturating_sub(1);
                    if !lock(&WRITING).contains(k) {
                        s.again();
                    }
                }
            }
        }
    }
}

/// See [`let_go`].
#[must_use]
pub struct LetGo {
    key: String,
    from: Vec<(Arc<Held>, bool)>,
}

/// Lets go of a file PUNI itself is about to write or delete, for as long as
/// the result lives. Everything in PUNI that writes a file a rule may keep
/// closed calls this first.
pub fn let_go(path: &Path) -> LetGo {
    let live = live();
    let mut k = key(path);
    if !live.is_empty() {
        let real = key(&super::real_path(path));
        for h in &live {
            lock(&h.by_right).extend([k.clone(), real.clone()]);
        }
        if !live.iter().any(|h| lock(&h.slots).contains_key(&k) || lock(&h.rules).contains_key(&k)) {
            k = real;
        }
    }
    lock(&WRITING).push(k.clone());
    let mut from = Vec::new();
    for h in live {
        for rules in [true, false] {
            let mut slots = lock(if rules { &h.rules } else { &h.slots });
            if let Some(s) = slots.get_mut(&k) {
                s.file = None;
                from.push((h.clone(), rules));
            }
        }
    }
    LetGo { key: k, from }
}

impl Drop for LetGo {
    fn drop(&mut self) {
        let goes_on = {
            let mut w = lock(&WRITING);
            if let Some(i) = w.iter().position(|k| *k == self.key) {
                w.swap_remove(i);
            }
            w.contains(&self.key)
        };
        // (Somebody else in PUNI is still at it: then he holds it again.)
        for (h, rules) in self.from.iter().filter(|_| !goes_on) {
            if let Some(s) = lock(if *rules { &h.rules } else { &h.slots }).get_mut(&self.key) {
                s.again();
            }
        }
    }
}

// ------------------------------------------------------------- remembering them

/// How a file can be given back.
enum Way {
    Text(Arc<Vec<u8>>),
    /// A large one is read out of the open file, which outlives its name.
    Open(File),
}

/// A file as it was before a command.
struct Kept {
    file: Seen,
    how: Way,
    /// NTFS' number of it: under that it is found wherever it was moved.
    id: Option<u64>,
    /// What closes it.
    by: usize,
}

struct Text {
    size: u64,
    time: Option<SystemTime>,
    text: Arc<Vec<u8>>,
    id: Option<u64>,
    used: Instant,
}

/// The text of the project's files, so that not every command reads them anew.
static TEXTS: Mutex<Option<HashMap<String, Text>>> = Mutex::new(None);

/// `large`: it is only held open, which outlives its name. `old`: it was seen a
/// while ago and may be another file by now, the owner's newest one.
fn keep(f: &Seen, by: usize, large: bool, old: bool) -> Option<Kept> {
    let mut f = f.clone();
    if f.away {
        return None;
    }
    if old {
        let now = fs::metadata(&f.path).ok()?;
        (f.size, f.time) = (now.len(), now.modified().ok());
    }
    let kept = |how, id| Some(Kept { file: f.clone(), how, id, by });
    if large {
        let file = open(&f.path, 7, 0)?;
        let id = id_of(&file);
        return kept(Way::Open(file), id);
    }
    if let Some(t) = lock(&TEXTS).as_mut().and_then(|t| t.get_mut(&f.key)).filter(|t| t.size == f.size && t.time == f.time) {
        t.used = Instant::now();
        return kept(Way::Text(t.text.clone()), t.id);
    }
    let mut file = open(&f.path, 7, 0)?;
    let mut text = Vec::with_capacity(f.size as usize);
    std::io::Read::read_to_end(&mut file, &mut text).ok()?;
    let (text, id) = (Arc::new(text), id_of(&file));
    lock(&TEXTS).get_or_insert_with(HashMap::new).insert(f.key.clone(), Text { size: f.size, time: f.time, text: text.clone(), id, used: Instant::now() });
    kept(Way::Text(text), id)
}

/// Does `f` for every one of `items`, several at a time: `each` of them are
/// worth a thread. `None`: the time was up before.
fn side_by_side<T: Sync, R: Send>(items: &[T], each: usize, until: Instant, f: impl Fn(&T) -> R + Sync) -> Vec<Option<R>> {
    let (next, done) = (AtomicUsize::new(0), items.iter().map(|_| Mutex::new(None)).collect::<Vec<Mutex<Option<R>>>>());
    let work = || {
        while let Some(i) = Some(next.fetch_add(1, Ordering::Relaxed)).filter(|i| *i < items.len() && Instant::now() <= until) {
            let r = f(&items[i]);
            *lock(&done[i]) = Some(r);
        }
    };
    std::thread::scope(|s| {
        for _ in 0..(items.len() / each).min(7) {
            // (Without a thread more the others have more to do.)
            let _ = std::thread::Builder::new().spawn_scoped(s, work);
        }
        work();
    });
    done.into_iter().map(|m| m.into_inner().unwrap_or_else(|p| p.into_inner())).collect()
}

/// Gives the memory back once no command has needed it for a while.
pub(super) fn forget_later() {
    static SOON: Mutex<bool> = Mutex::new(false);
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    if lock(&TEXTS).as_ref().is_none_or(|t| t.is_empty()) || std::mem::replace(&mut *lock(&SOON), true) {
        return;
    }
    rt.spawn(async {
        loop {
            tokio::time::sleep(KEPT_FOR / 3).await;
            let mut texts = lock(&TEXTS);
            let left = texts.as_mut().map_or(0, |t| {
                t.retain(|_, t| t.used.elapsed() < KEPT_FOR);
                t.len()
            });
            if left == 0 {
                *texts = None;
                *lock(&SOON) = false;
                return;
            }
        }
    });
}

#[cfg(windows)]
fn id_of(file: &File) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    (unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } != 0).then(|| (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64)
}

/// Whether the file with this number is still somewhere on the drive of `near`,
/// under another name: moved, not deleted. The recycle bin is such a place: it
/// is mostly the owner who puts files there.
#[cfg(windows)]
fn lives_on(near: &Path, id: u64) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::*;
    let Some(folder) = near.ancestors().find_map(|p| open(p, 7, FILE_FLAG_BACKUP_SEMANTICS)) else { return false };
    let mut wanted: FILE_ID_DESCRIPTOR = unsafe { std::mem::zeroed() };
    wanted.dwSize = std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32;
    wanted.Type = FileIdType;
    wanted.Anonymous.FileId = id as i64;
    let h = unsafe { OpenFileById(folder.as_raw_handle() as _, &wanted, FILE_READ_ATTRIBUTES, 7, std::ptr::null(), 0) };
    if h == INVALID_HANDLE_VALUE {
        return false;
    }
    let file = unsafe { File::from_raw_handle(h as _) };
    let mut name = [0u16; 1024];
    let n = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle() as _, name.as_mut_ptr(), name.len() as u32, 0) } as usize;
    let name = String::from_utf16_lossy(&name[..n.min(1024)]).to_lowercase();
    n > 0 && !name.contains("$extend")
}

/// Whether some program works with the file: Excel, with what the owner saved.
/// (A virus scanner only has a look.)
#[cfg(windows)]
fn is_open(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    let taken = || fs::OpenOptions::new().read(true).write(true).share_mode(0).open(path).is_err_and(|e| e.raw_os_error() == Some(32));
    [0, 100, 200, 400].into_iter().all(|ms| {
        std::thread::sleep(Duration::from_millis(ms));
        taken()
    })
}

#[cfg(not(windows))]
fn is_open(_path: &Path) -> bool {
    false
}

/// When a file was changed last, as the file system noted it.
#[cfg(windows)]
pub(super) fn changed_at(path: &Path) -> Option<SystemTime> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO};
    /// From 1601, where Windows' time begins, to 1970, in 100 ns.
    const TO_1970: i64 = 116_444_736_000_000_000;
    let file = open(path, 7, 0)?;
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle() as _, FileBasicInfo, &mut info as *mut _ as *mut core::ffi::c_void, std::mem::size_of::<FILE_BASIC_INFO>() as u32) } != 0;
    let since = u64::try_from(info.ChangeTime - TO_1970).ok().filter(|_| ok)?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(since.saturating_mul(100)))
}

#[cfg(not(windows))]
pub(super) fn changed_at(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(not(windows))]
fn id_of(_file: &File) -> Option<u64> {
    None
}

#[cfg(not(windows))]
fn lives_on(_near: &Path, _id: u64) -> bool {
    false
}

// ------------------------------------------------------------ around a command

/// What a command does besides, as far as it can be read.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Manner {
    /// It has Git bring other files into the folder. Held files would leave a
    /// checkout half done, which is worse than the change: they are compared
    /// afterwards instead, and only what Git did stays.
    pub(super) git: bool,
    /// A build or a package manager is a part of it.
    pub(super) builds: bool,
    /// It is nothing else than that: they write what they write by themselves,
    /// so nothing is held. What code of the project does below them is undone
    /// all the same.
    pub(super) free: bool,
    /// It runs a script of the project that is as Git has it: what builds make
    /// is that one's output.
    pub(super) own: bool,
}

/// What package managers write: their lists, and which versions they took.
const PACKAGES: &[&str] = &[
    "package.json", "package-lock.json", "npm-shrinkwrap.json", "yarn.lock", "pnpm-lock.yaml", "bun.lock", "bun.lockb", "cargo.toml", "cargo.lock", "pyproject.toml", "poetry.lock", "uv.lock", "pdm.lock", "pipfile", "pipfile.lock", "composer.json", "composer.lock",
    "gemfile", "gemfile.lock", "go.mod", "go.sum", "packages.lock.json", "gradle.lockfile", "pubspec.lock", "flake.lock",
];

/// Files kept closed for one command: held, or compared when it is over.
pub(super) struct Files {
    closed: Vec<Closed>,
    project: PathBuf,
    elsewhere: Vec<PathBuf>,
    workspace: PathBuf,
    manner: Manner,
    /// The command itself, in small letters.
    pub(super) command: String,
    pub(super) held: Arc<Held>,
    /// What is held, by what closes it: to explain why a command failed.
    names: Vec<(String, String, usize)>,
    before: Option<Arc<Look>>,
    /// New files are looked for afterwards.
    compares: bool,
    kept: Vec<Kept>,
    /// What the owner had not committed yet, when Git is told to throw such
    /// things away.
    unsaved: HashSet<String>,
    began: SystemTime,
    /// What the command and all it started did, and when: a file that came while
    /// they did nothing, or a larger one than they wrote, is somebody else's.
    pub(super) diary: Option<Diary>,
    /// What other commands let go of for this one.
    lent: Option<Lent>,
    pub(super) more: Vec<String>,
}

/// When something was last done to a file: written, renamed, moved, linked.
fn touched(path: &Path) -> Option<SystemTime> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO};
        // (To read its times only, whoever has it open.)
        let file = fs::OpenOptions::new().access_mode(0x80).share_mode(7).custom_flags(0x0200_0000).open(path).ok()?;
        let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle() as _, FileBasicInfo, &mut info as *mut _ as *mut core::ffi::c_void, std::mem::size_of::<FILE_BASIC_INFO>() as u32) };
        // Counted from 1601 on, in steps of 100 ns.
        let since = u64::try_from(info.ChangeTime).ok().filter(|_| ok != 0)?.checked_sub(116_444_736_000_000_000)?;
        Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(since.checked_mul(100)?))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Whether Windows counts what a program copies as written by it. (One that
/// copies inside the system may not.) Tried once, with a file of its own.
fn copies_are_counted() -> bool {
    static KNOWN: LazyLock<bool> = LazyLock::new(|| {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};
            const SIZE: usize = 400_000;
            let written = || {
                let mut io: IO_COUNTERS = unsafe { std::mem::zeroed() };
                (unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) } != 0).then_some(io.WriteTransferCount)
            };
            let name = std::env::temp_dir().join(format!("puni-{}", uuid::Uuid::new_v4().simple()));
            let copy = name.with_extension("2");
            let counted = fs::write(&name, vec![7u8; SIZE]).ok().and_then(|_| {
                let before = written()?;
                fs::copy(&name, &copy).ok()?;
                Some(written()?.saturating_sub(before) >= SIZE as u64)
            });
            let _ = (fs::remove_file(&name), fs::remove_file(&copy));
            counted.unwrap_or(false)
        }
        #[cfg(not(windows))]
        false
    });
    *KNOWN
}

/// Where a file in a closed place comes from.
enum Came {
    /// The command made it.
    New,
    /// Somebody else put it there.
    Otherwise,
    /// It was in the same folder before, under another name.
    Renamed,
    /// It was somewhere else before; where, if that can be told.
    Moved(Option<PathBuf>),
}

/// What became of a file that was not to be there, not to be gone or not to be
/// changed.
pub(super) struct Undone {
    pub(super) violation: Violation,
    /// For the owner.
    pub(super) notice: String,
}

/// The last look, for the next command a moment later.
static LAST: Mutex<Option<(String, Instant, Arc<Look>)>> = Mutex::new(None);

impl Files {
    /// Finds and holds what `closed` speaks of. `rules`: the files the rules
    /// themselves stand in; `elsewhere`: folders outside the project the
    /// command works in.
    pub(super) fn hold(closed: Vec<Closed>, rules: &[PathBuf], project: &Path, elsewhere: &[PathBuf], workspace: &Path, manner: Manner) -> Self {
        let mut files = Self::take_hold(closed, rules, project, elsewhere, workspace, manner);
        let folders: Vec<String> = std::iter::once(&files.project).chain(elsewhere).map(|p| key(p)).collect();
        let lent = Lent::to(&files.held, &folders, |said| manner.free || manner.git || !files.closed.iter().any(|c| c.said == said));
        files.lent = Some(lent).filter(|l| !l.0.is_empty());
        files
    }

    /// Holds the same once more, for programs the command left running: they
    /// are no build and no checkout, but may be the project's own. Nothing when
    /// no rule closes any.
    pub(super) fn same_again(&self) -> Option<impl FnOnce() -> Self + Send + 'static> {
        let (closed, project, elsewhere, workspace) = (self.closed.clone(), self.project.clone(), self.elsewhere.clone(), self.workspace.clone());
        let manner = Manner { own: self.manner.own, ..Manner::default() };
        (!closed.is_empty()).then_some(move || Self::hold(closed, &[], &project, &elsewhere, &workspace, manner))
    }

    fn take_hold(closed: Vec<Closed>, rules: &[PathBuf], project: &Path, elsewhere: &[PathBuf], workspace: &Path, manner: Manner) -> Self {
        let held = Arc::new(Held::default());
        {
            let mut live = lock(&LIVE);
            live.retain(|h| h.strong_count() > 0);
            live.push(Arc::downgrade(&held));
        }
        for f in rules {
            // An editor may be at it for a moment.
            for wait in [0, 15, 40] {
                std::thread::sleep(Duration::from_millis(wait));
                if held.add(&held.rules, f, false, &"".into()) || !f.exists() {
                    break;
                }
            }
        }
        // (As Windows names it: patterns are compared with that.)
        let project = &super::real_path(project);
        let mut files = Self { project: project.clone(), elsewhere: elsewhere.to_vec(), workspace: workspace.to_path_buf(), manner, command: String::new(), held, names: Vec::new(), before: None, compares: false, kept: Vec::new(), unsaved: HashSet::new(), began: SystemTime::now(), diary: None, lent: None, more: Vec::new(), closed };
        if files.closed.is_empty() {
            return files;
        }
        let home = Home::new(&project.to_string_lossy());
        let gone = files.closed.iter().position(|c| c.how == How::Gone && !c.data).or_else(|| files.closed.iter().position(|c| c.how == How::Gone));
        files.compares = gone.is_some() || files.closed.iter().any(|c| c.how == How::Create || c.how == How::Outside && !c.leaves_new() || c.how == How::Write && c.patterns[0].may_be_folder(project) && !c.targets(&home)[0].spares_new);
        // What is compared afterwards has to be seen as it is now.
        let fresh = files.compares || manner.git || manner.free;
        let same = format!("{}\n{:?}", key(project), files.closed.iter().map(|c| (c.how, &c.said, &c.patterns)).collect::<Vec<_>>());
        let last = lock(&LAST).as_ref().filter(|(k, at, l)| *k == same && if l.complete { !fresh && at.elapsed() < FRESH } else { at.elapsed() < if l.all.len() < SMALL { FRESH } else { LARGE } }).map(|(_, _, l)| l.clone());
        let old = last.is_some();
        let found = last.unwrap_or_else(|| {
            let l = Arc::new(look_in(&files.closed, &home, project, workspace, manner, LONGEST, true));
            if !fresh || !l.complete {
                *lock(&LAST) = Some((same, Instant::now(), l.clone()));
            }
            l
        });
        // What is there already in the other folders it works in is kept from
        // it, too. (New files are only looked for in the project.)
        let others: Vec<Look> = elsewhere.iter().map(|d| look_in(&files.closed, &home, d, workspace, manner, LONGEST_ELSEWHERE, false)).collect();
        let said: Vec<Arc<str>> = files.closed.iter().map(|c| c.said.as_str().into()).collect();
        let mut room = MOST_OF_ALL;
        let mut fits = |f: &Seen, most: u64| {
            let ok = f.size <= most && f.size as usize <= room;
            room -= if ok { f.size as usize } else { 0 };
            ok
        };
        // Which are held, and which remembered (or only kept open).
        let (mut to_hold, mut to_keep): (Vec<(&Seen, usize)>, Vec<(&Seen, usize, bool)>) = Default::default();
        let mut had: HashSet<&str> = HashSet::new();
        for (f, i) in found.held.iter().chain(others.iter().flat_map(|l| &l.held)) {
            let c = &files.closed[*i];
            if manner.free && files.is_theirs(f, c) && !c.names(f) || manner.own && c.how == How::Write && f.is_made() || !had.insert(&f.key) {
                continue;
            }
            if (manner.free || manner.git) && fits(f, if c.how == How::Outside { MOST_OF_ONE } else { MOST_OF_NAMED }) {
                to_keep.push((f, *i, false));
            } else if !manner.free {
                to_hold.push((f, *i));
            }
        }
        if let Some(g) = gone.filter(|g| !found.more.contains(g)) {
            for f in found.files.values().chain(others.iter().flat_map(|l| l.files.values())).filter(|f| f.is_of_worth() && !(files.closed[g].data && is_left_behind(&f.path))) {
                let small = fits(f, MOST_OF_ONE);
                if small || !manner.free {
                    to_keep.push((f, g, !small));
                }
            }
        }
        let until = Instant::now() + LONGEST_OPENING * if to_hold.len() + to_keep.len() < SMALL / 4 { 3 } else { 1 };
        let mut late: HashSet<usize> = found.more.iter().chain(&found.partly).chain(others.iter().flat_map(|l| &l.more)).copied().collect();
        let held = side_by_side(&to_hold, 16, until, |(f, i)| files.held.add(&files.held.slots, &f.path, files.closed[*i].how == How::Delete, &said[*i]));
        for ((f, i), done) in to_hold.iter().zip(held) {
            match done {
                Some(true) => files.names.push((f.inner().unwrap_or(&f.key).to_string(), f.name(), *i)),
                Some(false) => {}
                None => {
                    late.insert(*i);
                }
            }
        }
        let kept = side_by_side(&to_keep, 16, until, |(f, i, large)| keep(f, *i, *large, old));
        for ((f, i, large), done) in to_keep.iter().zip(kept) {
            match done {
                Some(k) => {
                    if k.is_some() && *large {
                        files.names.push((f.inner().unwrap_or(&f.key).to_string(), f.name(), *i));
                    }
                    files.kept.extend(k);
                }
                None => {
                    late.insert(*i);
                }
            }
        }
        files.more = (0..files.closed.len()).filter(|i| late.contains(i)).map(|i| files.closed[i].says()).collect();
        {
            let mut many = lock(&TOO_MANY);
            for (i, c) in files.closed.iter().enumerate() {
                if late.contains(&i) { many.insert(c.said.clone()) } else { many.remove(&c.said) };
            }
        }
        if manner.git && !manner.free && !files.kept.is_empty() {
            files.unsaved = git_root(project).map(|r| uncommitted(&r)).unwrap_or_default();
        }
        if fresh {
            files.before = Some(found);
        }
        files
    }

    /// Whether a build or a package manager may well have written this file: its
    /// output, its lists, what Git does not keep (unless the rule names it, or
    /// wants none of its kind: `*.exe` is what a compiler makes).
    fn is_theirs(&self, f: &Seen, c: &Closed) -> bool {
        let named = c.patterns.iter().any(|p| !p.is_all() && !p.raw.contains(['*', '?']));
        f.is_made() || f.ignored && !named && (!c.is_kind() || f.is_byproduct()) || f.path.file_name().is_some_and(|n| PACKAGES.contains(&n.to_string_lossy().to_lowercase().as_str()))
    }

    /// The files that hold the rules may be written again.
    pub(super) fn drop_rules(&self) {
        self.held.drop_rules();
    }

    /// Lets go of everything and undoes what a rule forbids and could not be
    /// held off. Once only. `code`: something of the project ran, not only
    /// tools.
    pub(super) fn after(&mut self, code: bool) -> Vec<Undone> {
        self.held.drop_all();
        // (Beside this command another one ran that nothing kept from them.)
        let lent = self.lent.take();
        let code = code || lent.is_some();
        let kept = std::mem::take(&mut self.kept);
        // Tools alone may do what they do for their work, but for a kind of file
        // that is not to be made at all (`Cấm tạo: *.exe` and `rustc x.rs`).
        let tools = self.manner.free && !code;
        // (Git alone brings back what the owner had put away.)
        // Nor may they change a file the rule calls by its name: `uv version
        // --bump` and "Không sửa file pyproject.toml.", `turbo run format` and
        // "Không sửa thư mục test.".
        let named = |k: &Kept| {
            let c = &self.closed[k.by];
            c.names(&k.file) || c.names_folder_of(&k.file) && !self.is_theirs(&k.file, c)
        };
        let kept: Vec<Kept> = if tools { kept.into_iter().filter(named).collect() } else { kept };
        let Some(before) = self.before.take().filter(|_| !tools || !kept.is_empty() || self.manner.builds && self.closed.iter().any(Closed::is_kind)) else { return Vec::new() };
        // (Cut short it would tell nothing.)
        let home = Home::new(&self.project.to_string_lossy());
        let now = if self.compares && before.complete { look_in(&self.closed, &home, &self.project, &self.workspace, self.manner, LONGEST * 3, true) } else { Look::default() };
        let new = new_files(&before, &now);
        let mut git = Git::new(&before.logs, self.began);
        let mut out = Vec::new();
        self.put_aside(&before, &new, &home, &mut git, tools, &mut out);
        self.give_back(&new, kept, &mut git, &mut out);
        out
    }

    /// Where a file comes from that is in a closed place now. One of the owner's
    /// never leaves their folders. `gone`: what was there before and is not any
    /// more, looked for once.
    fn came<'b>(&self, before: &'b Look, f: &Seen, tools: bool, gone: &mut Option<Vec<&'b str>>) -> Came {
        let began = self.began - Duration::from_millis(50);
        let made = fs::metadata(&f.path).and_then(|m| m.created()).ok();
        let new = !made.is_some_and(|t| t < began);
        if self.by_others(f, made.filter(|_| new), tools) {
            return Came::Otherwise;
        }
        if new {
            return Came::New;
        }
        let large = copies_are_counted() && self.diary.as_ref().is_some_and(|d| f.size > d.total().bytes);
        // It is older than the command: moved here, which writes nothing.
        let gone = gone.get_or_insert_with(|| before.all.iter().map(String::as_str).filter(|k| !super::reach::is_there(Path::new(""), k)).collect());
        let (name, file) = (f.key.rsplit('/').next().unwrap_or(""), f.path.file_name());
        // (A copy may have the time of what was copied: then none that could
        // have been this one is gone.)
        let (folder, ending) = (f.key.rsplit_once('/').map_or("", |(d, _)| d), f.short().1);
        let split = || gone.iter().filter_map(|k| k.rsplit_once('/'));
        if split().any(|(d, _)| d == folder) {
            return Came::Renamed;
        }
        // Under its old name, or the only one of its kind that is gone.
        let same: Vec<(&str, &str)> = split().filter(|(_, n)| *n == name).collect();
        let alike: Vec<(&str, &str)> = split().filter(|(_, n)| !ending.is_empty() && n.rsplit_once('.').is_some_and(|(_, e)| e == ending)).collect();
        // (`Component.tsx`, not `component.tsx`.)
        let written = |d: &str, n: &str| before.written.get(&format!("{d}/{n}")).cloned().unwrap_or_else(|| n.to_string());
        let old = match (&same[..], &alike[..]) {
            ([(d, n), ..], _) => file.map(|_| (*d, written(d, n))),
            (_, [(d, n)]) => Some((*d, written(d, n))),
            (_, []) => {
                // Another name for a file that is where it was is no owner's
                // doing; one from a place nobody looks at may be.
                return if large && super::reach::names_of(&f.path).len() < 2 { Came::Otherwise } else { Came::New };
            }
            _ => None,
        };
        Came::Moved(old.map(|(d, n)| PathBuf::from(crate::workspaces::native_path(d)).join(n)).filter(|p| p.parent().is_some_and(Path::is_dir)))
    }

    /// Whether the owner put the file there while the command ran: it did nothing
    /// at that time, or wrote less than the file holds. `made`: when, for one
    /// that is new. (A linker writes in ways that are not counted.)
    fn by_others(&self, f: &Seen, made: Option<SystemTime>, tools: bool) -> bool {
        let Some(diary) = &self.diary else { return false };
        let total = made.is_some() && copies_are_counted() && f.size > diary.total().bytes;
        let Some(last) = touched(&f.path) else { return total };
        let did = diary.during(made.unwrap_or(last), made.map_or(last, |m| m.max(last)));
        did.acts == 0 || total || made.is_some() && !tools && copies_are_counted() && (f.size > did.bytes || did.writes == 0 && f.size > 0)
    }

    /// `cp -r docs backup/`: the folder a new file lies in only bears the name
    /// of the closed one, which was there before while this one was not.
    fn is_copy(&self, before: &Look, t: &Target, f: &Seen) -> bool {
        let named = |d: &str| t.meets_text(d) != Meets::No;
        let Some(top) = f.key.match_indices('/').map(|(i, _)| &f.key[..i]).find(|d| named(d)) else { return false };
        let copy = !before.folders.contains(top) && before.folders.iter().any(|d| named(d));
        if copy {
            super::reach::note_copy(top);
        }
        copy
    }

    /// Whether the owner allowed another command meanwhile to do what `c` closes.
    fn is_waived(&self, c: &Closed) -> bool {
        lock(&self.held.waived).contains(c)
    }

    fn put_aside(&self, before: &Look, new: &[&Seen], home: &Home, git: &mut Git, tools: bool, out: &mut Vec<Undone>) {
        let targets: Vec<Vec<Target>> = self.closed.iter().map(|c| c.targets(home)).collect();
        // (File systems keep their own time, a tick behind.)
        let began = self.began - Duration::from_millis(50);
        let to = aside_folder();
        let mut gone = None;
        let mut back: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        // By what closes them: the names of what was moved, and of what could not be.
        let mut by: BTreeMap<usize, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for f in new {
            // Where no new file may be at all, another name makes none, and what
            // the project's own script writes is no work of the agent's.
            let spared = |c: &Closed| (c.is_all() || c.how == How::Outside) && (self.manner.own || fs::metadata(&f.path).and_then(|m| m.created()).is_ok_and(|t| t < began));
            let Some((i, c)) = self.closed.iter().enumerate().find(|(i, c)| (!tools || c.is_kind()) && c.closes_new(&targets[*i], f) && !self.is_waived(c) && !spared(c)) else { continue };
            if c.how == How::Write && self.is_copy(before, &targets[i][0], f) {
                continue;
            }
            match self.came(before, f, tools, &mut gone) {
                Came::New => {}
                Came::Otherwise | Came::Renamed => continue,
                // Another name makes no new file; out of a closed folder it goes
                // back to where it was, or aside when nobody knows where that is.
                Came::Moved(_) if c.how != How::Write => continue,
                Came::Moved(old) => {
                    if old.is_some_and(|o| !o.exists() && fs::rename(&f.path, o).is_ok()) {
                        back.entry(i).or_default().push(f.name());
                        continue;
                    }
                }
            }
            // PUNI made it, or somebody else in the cloud.
            let builds = self.manner.free || self.manner.builds && c.how == How::Outside;
            if f.away || lock(&self.held.by_right).contains(&f.key) || builds && self.is_theirs(f, c) || self.manner.own && f.is_made() {
                continue;
            }
            // What Excel or LibreOffice lays beside a file it has open.
            let name = f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.starts_with("~$") || name.starts_with(".~lock") || git.did(f) {
                continue;
            }
            let moved = move_to(&f.path, &to.join(inside(f))).is_some();
            let names = by.entry(i).or_default();
            if moved { &mut names.0 } else { &mut names.1 }.push(f.name());
            // Folders that came with it.
            let mut dir = f.path.parent();
            while let Some(d) = dir.filter(|d| !before.folders.contains(&key(d)) && *d != self.project && fs::remove_dir(d).is_ok()) {
                dir = d.parent();
            }
        }
        for (i, names) in back {
            let (c, names) = (&self.closed[i], listed(&names));
            out.push(Undone {
                violation: c.violation(format!("the command moved a file to {names}, where this rule allows no change; it is back where it was"), "leave it there and tell the user"),
                notice: say!("A command moved files to a place the rule “{}” keeps closed; PUNI moved them back: {names}", "Một lệnh đã chuyển tệp vào chỗ quy tắc “{}” đang khoá; PUNI đã chuyển về chỗ cũ: {names}", c.says()),
            });
        }
        let place = shown(&to);
        for (i, (moved, stuck)) in by {
            let c = &self.closed[i];
            if !moved.is_empty() {
                let names = listed(&moved);
                out.push(Undone {
                    violation: c.violation(format!("the command made {names}, where this rule allows no new file; it was moved to {place}"), "leave it there and tell the user, or write it to a place the rules allow"),
                    notice: say!("A command made files where the rule “{}” allows none; PUNI moved them to {place}: {names}", "Một lệnh đã tạo tệp ở chỗ quy tắc “{}” không cho; PUNI đã chuyển sang {place}: {names}", c.says()),
                });
            }
            if !stuck.is_empty() {
                let names = listed(&stuck);
                out.push(Undone {
                    violation: c.violation(format!("the command made {names}, where this rule allows no new file; a program has it open, so it could not be moved away"), "tell the user"),
                    notice: say!("A command made files where the rule “{}” allows none; a program has them open, so they are still there: {names}", "Một lệnh đã tạo tệp ở chỗ quy tắc “{}” không cho; tệp đang mở trong một chương trình nên vẫn còn đó: {names}", c.says()),
                });
            }
        }
    }

    fn give_back(&self, new: &[&Seen], kept: Vec<Kept>, git: &mut Git, out: &mut Vec<Undone>) {
        let to = aside_folder();
        // By what closes them: gone and put back, changed and put back, lost.
        let mut by: BTreeMap<usize, [Vec<String>; 3]> = BTreeMap::new();
        let mut stash = false;
        // What belongs to one state of a database comes back only with that:
        // beside a newer one SQLite would play the old state back.
        let away: HashSet<String> = kept.iter().filter(|k| !k.file.path.exists()).map(|k| k.file.key.clone()).collect();
        for k in kept.into_iter().filter(|k| database_of(&k.file.key).is_none_or(|d| away.contains(d))) {
            let (f, how) = (&k.file, self.closed[k.by].how);
            if lock(&self.held.by_right).contains(&f.key) || self.is_waived(&self.closed[k.by]) {
                continue;
            }
            let now = fs::symlink_metadata(&f.path);
            let missing = now.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            let changed = now.is_ok_and(|m| matches!(how, How::Write | How::Outside) && (m.len() != f.size || m.modified().ok() != f.time));
            if !missing && !changed || changed && is_open(&f.path) {
                continue;
            }
            let text = match k.how {
                Way::Text(t) => Some(t),
                Way::Open(mut file) => {
                    use std::io::{Read, Seek};
                    let mut t = Vec::new();
                    file.rewind().and_then(|_| file.read_to_end(&mut t)).is_ok().then(|| Arc::new(t))
                }
            };
            let same = |p: &Path| text.as_ref().is_some_and(|t| fs::read(p).is_ok_and(|now| now == **t));
            if changed && same(&f.path) {
                continue;
            }
            // Another name is no deletion, where only deleting is forbidden.
            let moved = || k.id.is_some_and(|id| lives_on(&f.path, id)) || new.iter().any(|n| n.size == f.size && same(&n.path));
            if missing && (how == How::Gone && (moved() || git.stashed(f)) || git.has_it_elsewhere(f)) {
                continue;
            }
            if git.did(f) {
                if !self.unsaved.contains(&f.key) {
                    if git.put_right(f, &to.join(inside(f))) {
                        by.entry(k.by).or_default()[usize::from(changed)].push(f.name());
                    }
                    continue;
                }
                // The owner's own work in it: still there, or thrown away?
                if changed && git.is_changed(f) {
                    continue;
                }
            }
            stash |= git.stashed(f);
            // What stands there now may be somebody's work: it is kept.
            let saved = !changed || copy_to(&f.path, &to.join(inside(f))).is_some();
            let done = saved && text.is_some_and(|t| f.path.parent().is_some_and(|d| fs::create_dir_all(d).is_ok()) && fs::write(&f.path, &*t).is_ok());
            if let (true, Some(t), Ok(file)) = (done, f.time, fs::OpenOptions::new().write(true).open(&f.path)) {
                let _ = file.set_modified(t);
            }
            by.entry(k.by).or_default()[if !done { 2 } else { usize::from(changed) }].push(f.name());
        }
        let rest = if stash { "; Git's stash holds a copy of it, so `git stash pop` will refuse: take only the other files out (git checkout stash@{0} -- <file>)" } else { "" };
        for (i, mut names) in by {
            let c = &self.closed[i];
            names.iter_mut().for_each(|n| n.sort());
            let [gone, changed, lost] = names.map(|n| (!n.is_empty()).then(|| listed(&n)));
            if let Some(names) = gone {
                out.push(Undone {
                    violation: c.violation(format!("the command removed {names}; it was put back"), &format!("leave the files where they are; tell the user which ones you would delete{rest}")),
                    notice: say!("A command removed files against the rule “{}”; PUNI put them back: {names}", "Một lệnh đã xoá tệp, trái quy tắc “{}”; PUNI đã trả lại: {names}", c.says()),
                });
            }
            if let Some(names) = changed {
                let place = shown(&to);
                out.push(Undone {
                    violation: c.violation(format!("the command changed {names}; it was put back as it was (what was changed is in {place})"), &format!("leave it as it is; tell the user what you would change{rest}")),
                    notice: say!("A command changed files against the rule “{}”; PUNI put them back as they were, the changed ones are in {place}: {names}", "Một lệnh đã sửa tệp, trái quy tắc “{}”; PUNI đã trả lại như cũ, bản bị sửa nằm ở {place}: {names}", c.says()),
                });
            }
            if let Some(names) = lost {
                out.push(Undone {
                    violation: c.violation(format!("the command removed or changed {names}; it could not be put back"), "tell the user at once"),
                    notice: say!("A command removed or changed files against the rule “{}”, and PUNI could not put them back: {names}", "Một lệnh đã xoá hoặc sửa tệp, trái quy tắc “{}”, và PUNI không trả lại được: {names}", c.says()),
                });
            }
        }
    }

    /// Why a command could not write or delete a file: without it the model
    /// looks for another cause. When it says which file, and failed, that is a
    /// rule somebody tried to break.
    pub(super) fn explain(&self, output: &str, failed: bool) -> Option<(String, Option<Violation>)> {
        const BUSY: &[&str] = &["device or resource busy", "being used by another process", "permission denied", "ebusy", "eperm"];
        const REFUSED: &[&str] = &["eacces", "access is denied", "access to the path", "cannot access the file", "invalid argument", "operation not permitted", "unable to unlink"];
        // Errors stand at the end: thousands of names are not looked for in
        // megabytes of output.
        let output = &output[output.floor_char_boundary(output.len().saturating_sub(20_000))..];
        // A program may fail without a word (`curl -s -o a.csv …`): then only the
        // command tells which file it was about.
        let silent = failed && output.trim().is_empty();
        let low = if silent { &self.command } else { output }.to_lowercase().replace("\\\\", "/").replace('\\', "/");
        if silent {
            let (_, name, i) = self.names.iter().find(|(inner, _, _)| low.contains(inner.as_str()))?;
            return Some((format!("({name} is kept closed by the owner's rule \"{}\" while a command runs: that may be why this failed.)", self.closed[*i].says()), None));
        }
        let busy = BUSY.iter().any(|r| low.contains(r));
        if !busy && !REFUSED.iter().any(|r| low.contains(r)) {
            return None;
        }
        // (The other files with rules bear the same name, or one like it.)
        if let Some(n) = ["RULES.md", "rules-trust.json", "RULE.md"].iter().find(|n| low.contains(&n.to_lowercase())) {
            let v = Violation { rule: say!("The owner's rules", "Quy tắc của chủ máy"), kind: Kind::Words, ..Default::default() };
            return Some((format!("({n} holds the owner's rules: nothing can write, move or delete it while a command runs, and that is the cause. Leave it as it is; only the owner changes it, in Settings.)"), failed.then_some(v)));
        }
        let short = |inner: &str| inner.rsplit('/').next().unwrap_or(inner).to_string();
        // `mv: cannot move 'data'`: a folder above it.
        let words: HashSet<&str> = low.split(|c: char| c.is_whitespace() || "'\"`:‘’".contains(c)).map(|w| w.trim_end_matches('/')).filter(|w| !w.is_empty()).collect();
        let above = |inner: &str| Path::new(inner).ancestors().skip(1).filter_map(Path::to_str).filter(|d| !d.is_empty()).any(|d| words.iter().any(|w| *w == d || w.strip_suffix(d).is_some_and(|r| r.ends_with('/'))));
        let named = self.names.iter().find(|(inner, _, _)| low.contains(inner.as_str())).or_else(|| self.names.iter().find(|(inner, _, _)| inner.len() > 4 && low.contains(&short(inner)) || above(inner)));
        let build = if self.manner.builds { " A build or a package manager is not kept from what it makes when it runs as a command of its own." } else { "" };
        let Some((_, name, i)) = named else {
            // It names none of them: that may still be why.
            let c = &self.closed[self.names.first().filter(|_| failed && busy && !low.contains("publickey"))?.2];
            return Some((format!("(While a command runs, files are kept closed by the owner's rule \"{}\". If one of them could not be written, moved or deleted, that is the cause: do not look for another one or for a way around it.{build})", c.says()), None));
        };
        let c = &self.closed[*i];
        let how = match c.how {
            How::Delete => "while a command runs it can be written, but not deleted, moved or replaced. To change it use edit_file",
            How::Gone => "while a command runs it cannot be deleted for good, and the folder it lies in cannot be moved",
            _ => "while a command runs nothing can write, move or delete it, nor move or delete a folder above it (a program that only reads it but wants it for itself alone fails as well: read it with read_file, or let another program read it, tar or Python)",
        };
        // It only reads, but opens each file as if to write it.
        if low.contains("ziparchivehelper") {
            return Some((format!("({name}: kept closed by the owner's rule \"{}\"; Compress-Archive wants to write to what it packs. Pack it with `tar -a -c -f <name>.zip <folder>`, which only reads.)", c.says()), None));
        }
        let last = if c.ask { "To have the owner asked, name the file in a command or an edit of its own." } else { "Do not look for another cause or another way." };
        let v = failed.then(|| c.violation(format!("the command tried to change {name}"), ""));
        Some((format!("({name}: kept closed by the owner's rule \"{}\"; {how}. {last}{build})", c.says()), v))
    }
}

/// Where files are put that must not be where they are.
fn aside_folder() -> PathBuf {
    crate::config::data_dir().join("put-aside").join(chrono::Local::now().format("%Y%m%d-%H%M%S").to_string())
}

/// The place of a file in there.
fn inside(f: &Seen) -> String {
    f.name().replace(':', "").trim_start_matches('/').to_string()
}

fn shown(path: &Path) -> String {
    clean_win_path_str(&path.to_string_lossy()).replace('\\', "/")
}

/// Moves a file there, as `name`.
pub(super) fn aside(path: &Path, name: &Path) -> Option<PathBuf> {
    move_to(path, &aside_folder().join(name))
}

/// `there`, or a name beside it that is still free: two commands may end within
/// one second.
fn free_place(there: &Path) -> Option<PathBuf> {
    fs::create_dir_all(there.parent()?).ok()?;
    let taken = |n: usize| there.with_file_name(format!("{n}-{}", there.file_name().unwrap_or_default().to_string_lossy()));
    std::iter::once(there.to_path_buf()).chain((2..50).map(taken)).find(|p| !p.exists())
}

fn copy_to(path: &Path, there: &Path) -> Option<PathBuf> {
    let there = free_place(there)?;
    fs::copy(path, &there).ok().map(|_| there)
}

fn move_to(path: &Path, there: &Path) -> Option<PathBuf> {
    let there = free_place(there)?;
    // (Another drive: copied, then taken away here.)
    if fs::rename(path, &there).is_ok() || fs::copy(path, &there).is_ok() && fs::remove_file(path).is_ok() {
        return Some(there);
    }
    let _ = fs::remove_file(&there);
    None
}

/// `a, b, c (+4)`
fn listed(names: &[String]) -> String {
    let more = names.len().saturating_sub(5);
    let first = names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if more > 0 { format!("{first} (+{more})") } else { first }
}

#[cfg(test)]
#[path = "locks_tests.rs"]
mod tests;
