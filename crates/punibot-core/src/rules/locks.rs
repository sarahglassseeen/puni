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
//! those who may: what is gone afterwards comes back. It does so as well when
//! PUNI ends before the command does, at the next start ([`Copies`]).

use std::cell::LazyCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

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
/// ... and those of which only the size and the time are noted: so what became
/// of them is told at least.
const MOST_NOTED: usize = 2 * MOST;
/// How long looking for them may take, and how long opening them: a virus
/// scanner takes its time over every file it has not seen yet.
const LONGEST: Duration = Duration::from_millis(300);
/// ... in a folder outside the project the command works in.
const LONGEST_ELSEWHERE: Duration = Duration::from_millis(150);
const LONGEST_OPENING: Duration = Duration::from_millis(1_000);
/// ... and asking Git what is not committed yet, in many repositories.
const LONGEST_ASKING: Duration = Duration::from_secs(5);
/// ... and until another Git has let go of the index, for one command.
const LONGEST_WAITING: Duration = Duration::from_secs(2);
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
    // (Under a topic only what is looked up or sent is bounded, no file.)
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
            // (Where only one folder is opened a program goes on with its logs and
            // its caches; for its database see `leaves_written`.)
            How::Outside => f.at > 0 && (!f.ignored || f.is_ignored_work(self.patterns.is_empty())) && (self.patterns.is_empty() || !f.is_of_a_run()) && !its.iter().any(|t| t.opens(&f.path)),
            How::Create | How::Gone => false,
        }
    }

    /// `Chỉ sửa: src/**` leaves a program its database, wherever that lies: it is
    /// written all the time. But nobody deletes it. `key`: the end of it will do.
    fn leaves_written(&self, key: &str) -> bool {
        let name = key.rsplit('/').next().unwrap_or(key);
        self.how == How::Outside && !self.patterns.is_empty() && (database_of(name).is_some() || name.rsplit_once('.').is_some_and(|(_, e)| is_database(e)))
    }

    /// What it means for one of the files it covers.
    fn how_for(&self, key: &str) -> How {
        if self.leaves_written(key) { How::Delete } else { self.how }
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
        !f.is_made() && self.patterns.iter().any(is)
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
        let (name, ending) = self.short();
        is_leftover(name, ending) || database_of(name).is_some() || is_database(ending) || matches!(ending, "snap" | "out" | "prof" | "pprof" | "lcov") || self.is_of_a_tool()
    }

    /// Of the files that are there already what programs write while they run, and
    /// would make again: logs, caches. (Folders called `videos` or `.husky` hold
    /// somebody's work, and so do the lists of package managers.)
    fn is_of_a_run(&self) -> bool {
        let (name, ending) = self.short();
        is_leftover(name, ending) && !PACKAGES.contains(&name)
    }

    /// It has a name or a place that only tools use.
    fn is_of_a_tool(&self) -> bool {
        const FOLDERS: &[&str] = &["test-results", "testresults", "playwright-report", "test-reports", "allure-results", "allure-report", "mochawesome-report", "lcov-report", "screenshots", "videos", "__snapshots__", "storybook-static"];
        const FILES: &[&str] = &["coverage.xml", "coverage.json", "junit.xml", "report.xml", "lcov.info", "test-results.xml", "cobertura.xml", "next-env.d.ts", "expo-env.d.ts", "auto-imports.d.ts", "components.d.ts", ".pnp.cjs", ".pnp.loader.mjs", ".terraform.lock.hcl"];
        // Folders with a dot in front are a tool's own, but for these.
        const WORK: &[&str] = &[".github", ".gitlab", ".circleci", ".vscode", ".idea", ".devcontainer", ".claude", ".cursor", ".codex", ".gemini", ".punibot"];
        FILES.contains(&self.short().0) || self.dirs().any(|d| FOLDERS.contains(&d) || d.ends_with(".egg-info") || d.starts_with('.') && !WORK.contains(&d))
    }

    /// What tools clear away and write anew: what they leave behind, libraries
    /// they copy into the project, generated code.
    fn is_remade(&self) -> bool {
        let (name, ending) = self.short();
        is_leftover(name, ending) || matches!(ending, "snap" | "out" | "prof" | "pprof" | "lcov") || name.contains("generated") || self.dirs().any(|d| matches!(d, "vendor" | "pods" | "bower_components" | "gen") || d.contains("generated"))
    }

    /// `assets/index-a1b2c3.js` beside a newer one: what a bundler made before
    /// and makes anew under another name. Never a document. `came`: the names
    /// that are new in a folder since `began`, looked up once.
    fn is_old_output(&self, began: SystemTime, came: &mut HashMap<PathBuf, Vec<String>>) -> bool {
        const KINDS: &[&str] = &["js", "mjs", "cjs", "css", "map", "html", "json", "wasm", "woff", "woff2", "ttf", "eot", "svg", "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "mp4", "webm", "txt", "gz", "br"];
        if !KINDS.contains(&self.short().1) {
            return false;
        }
        // (It may have gone with a folder that bore such a name.)
        let Some((dir, top)) = missing_from(&self.path) else { return false };
        let name = top.file_name().unwrap_or_default().to_string_lossy();
        let is_new = |e: &fs::DirEntry| e.metadata().and_then(|m| m.created()).is_ok_and(|t| t >= began);
        let new = came.entry(dir.to_path_buf()).or_insert_with(|| fs::read_dir(dir).into_iter().flatten().flatten().filter(is_new).map(|e| e.file_name().to_string_lossy().into_owned()).collect());
        new.iter().any(|n| are_of_one_tool(n, &name))
    }

    fn inner(&self) -> Option<&str> {
        (self.at > 0).then(|| &self.key[self.at..])
    }

    /// Of more files than can be held the ones first that a command is most likely
    /// to touch: in the project, kept by Git, small, changed last.
    fn rank(&self) -> (bool, bool, bool, Reverse<Option<SystemTime>>) {
        (self.at == 0, self.ignored, self.size > MOST_OF_ONE, Reverse(self.time))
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

fn is_database(ending: &str) -> bool {
    matches!(ending, "db" | "db3" | "sqlite" | "sqlite3" | "s3db" | "rdb" | "aof")
}

/// Whether a tool made both names out of what the files hold: `index-a1b2c3.js`
/// and `main-d4e5f6.js` have such a part at the same place from the end. (A
/// photo somebody was sent has one, too, but not one like the other.)
fn are_of_one_tool(a: &str, b: &str) -> bool {
    let apart = |c: char| matches!(c, '-' | '.' | '_' | '~');
    let (Some((a, ending)), Some((b, its))) = (a.rsplit_once('.'), b.rsplit_once('.')) else { return false };
    if ending != its {
        return false;
    }
    if a.rsplit(apart).zip(b.rsplit(apart)).any(|(x, y)| x.len() == y.len() && is_hash(x) && is_hash(y)) {
        return true;
    }
    // The same name, and behind it as many letters (`index-bgfwqaKe.js.map`). Some
    // have `-` and `_` among them, and one in ten looks much like a word: then the
    // other one tells. Two such names of code or fonts no person has thought of.
    let same = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let Some(name) = a.as_bytes()[..same].iter().rposition(|c| apart(*c as char)) else { return false };
    let (x, y) = (&a[name + 1..], &b[name + 1..]);
    let ((x, more), (y, its)) = (x.split_once('.').unwrap_or((x, "")), y.split_once('.').unwrap_or((y, "")));
    let mixed = |t: &str| t.bytes().skip(1).any(|c| c.is_ascii_digit() || c.is_ascii_uppercase());
    let sure = |t: &str| is_hash(&t.replace(['-', '_'], ""));
    let odd = |t: &str| !t.contains(apart) && mixed(t);
    let code = |t: &str| matches!(ending, "js" | "mjs" | "cjs" | "css" | "map" | "woff" | "woff2" | "ttf" | "eot") && t.len() >= 8 && mixed(t) && t.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'));
    more == its && x.len() == y.len() && (sure(x) && (sure(y) || odd(y)) || sure(y) && odd(x) || code(x) && code(y))
}

/// `a1b2c3d4`, `DhkP3kqa`: letters and digits as no person mixes them.
fn is_hash(part: &str) -> bool {
    let b = part.as_bytes();
    let kind = |c: u8| if c.is_ascii_digit() { 0 } else if c.is_ascii_uppercase() { 1 } else { 2 };
    let turns = b.windows(2).filter(|w| kind(w[0]) != kind(w[1])).count();
    let hex = b.len() >= 8 && turns > 0 && b.iter().all(u8::is_ascii_hexdigit) && b.iter().any(u8::is_ascii_digit);
    (6..=64).contains(&b.len()) && b.iter().all(u8::is_ascii_alphanumeric) && (hex || turns > 2 && turns * 5 >= (b.len() - 1) * 2)
}

/// Whether a tool has written its own text anew: what says in front that it was
/// generated, lines nobody writes (`app.min.js`), a page that calls for what a
/// bundler has named now.
fn is_written_anew(was: &[u8], is: &[u8], name: &str, ending: &str) -> bool {
    const NOTES: &[&str] = &["generated by", "@generated", "code generated", "auto-generated", "autogenerated", "automatically generated"];
    let noted = |t: &[u8]| {
        let head = String::from_utf8_lossy(&t[..t.len().min(1_000)]).to_lowercase();
        NOTES.iter().any(|n| head.contains(n))
    };
    let endless = |t: &[u8]| t.split(|b| *b == b'\n').any(|l| l.len() > 2_000);
    let calls = |t: &[u8]| -> Vec<String> {
        let text = String::from_utf8_lossy(t);
        let names = text.split(['"', '\'']).filter(|p| p.ends_with(".js") || p.ends_with(".css")).filter_map(|p| p.rsplit('/').next());
        names.filter(|n| n.split(['-', '.', '_']).any(is_hash)).map(str::to_string).collect()
    };
    let renamed = || {
        let (old, new) = (calls(was), calls(is));
        !old.is_empty() && !new.is_empty() && old != new
    };
    let page = matches!(ending, "html" | "htm");
    !is_keepsake(name, ending) && noted(was) && noted(is)
        || (page || matches!(ending, "js" | "mjs" | "cjs" | "css" | "map")) && endless(was) && endless(is)
        || page && renamed()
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

/// The rules of which more files are closed than can be held: the others are only
/// protected by what is read in a command.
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
        // (`test.db`, not `latest.db`.)
        || matches!(ending, "db" | "sqlite" | "sqlite3") && ["latest", "contest", "protest"].iter().fold(name.to_string(), |n, w| n.replace(*w, "")).contains("test")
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
    /// What has found no place among them, see [`Look::share_places`],
    rest: Vec<(Seen, usize)>,
    /// ... and how many files that are of each of the closed places.
    left: Vec<usize>,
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
    /// Repositories.
    repos: Vec<PathBuf>,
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

    /// Where more is closed than can be held, the places go round by the rules: a
    /// folder with thousands of pictures takes none from the forty contracts of
    /// another line. Each rule gives its own to what is most likely to be touched.
    /// Those are the first to be opened as well, for the time may be up, too.
    fn share_places(&mut self, closed: &[Closed], targets: &[Vec<Target>]) {
        self.left = vec![0; closed.len()];
        if self.held.len() < SMALL / 4 {
            return;
        }
        let all = std::mem::take(&mut self.held);
        let too_many = all.len() > MOST;
        // (A contract may be one of the pictures, too: then it counts for the line
        // that closes fewer.)
        let covers = |i: usize, f: &Seen| closed[i].covers(&targets[i], f);
        let by: Vec<Vec<usize>> = all.iter().map(|(f, by)| if too_many { (0..closed.len()).filter(|i| covers(*i, f)).collect() } else { vec![*by] }).collect();
        let mut count = vec![0usize; closed.len()];
        by.iter().flatten().for_each(|i| count[*i] += 1);
        let mut its: Vec<Vec<usize>> = vec![Vec::new(); closed.len()];
        for (n, by) in by.iter().enumerate() {
            its[by.iter().copied().min_by_key(|i| count[*i]).unwrap_or(all[n].1)].push(n);
        }
        // Whoever needs fewer than his share leaves the others more.
        its.sort_by_key(Vec::len);
        let (mut free, mut rules) = (MOST, its.len());
        for mut its in its {
            its.sort_by_key(|n| all[*n].0.rank());
            let rest = its.split_off((free / rules).min(its.len()));
            free -= its.len();
            rules -= 1;
            rest.iter().flat_map(|n| &by[*n]).for_each(|i| self.left[*i] += 1);
            self.held.extend(its.into_iter().map(|n| all[n].clone()));
            self.rest.extend(rest.into_iter().map(|n| all[n].clone()));
        }
        if self.rest.len() > MOST_NOTED {
            self.rest.sort_by_key(|(f, _)| f.rank());
            self.rest.truncate(MOST_NOTED);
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
                        self.found.repos.push(dir.clone());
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
            self.found.held.push((f.clone(), i));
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
    l.found.repos.extend(git_root(folder));
    let mut whole = true;
    if closed.iter().any(|c| c.patterns.iter().any(|p| !p.absolute) || matches!(c.how, How::Outside | How::Gone)) {
        whole = l.walk(folder);
    }
    // A drive as a whole is too much to look at, and a server that is away
    // would hold everything up. What a link leads to (`mklink /J KeToan D:\So`)
    // lies elsewhere as well.
    let mut out_of_reach: Vec<usize> = Vec::new();
    let elsewhere: Vec<(usize, Option<PathBuf>)> = (0..closed.len())
        .flat_map(|i| closed[i].patterns.iter().zip(&l.targets[i]).map(move |(p, t)| (i, p, t)))
        .filter_map(|(i, p, t)| if p.absolute { Some((i, p.root())) } else { t.leads_to().map(|d| (i, Some(d.to_path_buf()))) })
        .collect();
    for (i, root) in elsewhere.into_iter().filter(|_| all) {
        // (As Windows writes it: Git tells `KeToan` from `ketoan`.)
        let Some(root) = root.filter(|r| !is_remote(r)).map(|r| super::real_path(&r)).filter(|r| !is_remote(r)) else {
            out_of_reach.push(i);
            continue;
        };
        let k = key(&root);
        if l.found.folders.contains(&k) || l.found.all.contains(&k) {
            continue;
        }
        l.found.repos.extend(git_root(if root.is_dir() { &root } else { root.parent().unwrap_or(&root) }));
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
    // (Of a project nobody could look at to its end `Chỉ sửa` holds nothing: what
    // was found by then are just any files.)
    out.held.retain(|(_, i)| whole || closed[*i].how != How::Outside);
    out.share_places(closed, &l.targets);
    if !whole {
        // (What came since the look nobody could tell from what was there.)
        out.rest.clear();
    }
    out.more = if whole { out_of_reach } else { (0..closed.len()).collect() };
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

/// Where Git keeps what belongs to this working folder alone. (In a worktree or
/// a submodule ".git" only says where that is.)
fn own_dir(root: &Path) -> PathBuf {
    let dot = root.join(".git");
    fs::read_to_string(&dot).ok().and_then(|t| t.trim().strip_prefix("gitdir:").map(|p| root.join(p.trim()))).unwrap_or(dot)
}

/// How a repository stands, read from Git's own files: that costs nothing
/// beside asking it.
#[derive(Debug, Clone, Default)]
struct Stand {
    /// How long its log of what the branch stood on is.
    log: usize,
    /// The commit the last line of it leads to.
    head: Option<String>,
    /// The tree Git laid into the folder last without a commit: a merge that
    /// stopped half-way, with the marks of the conflict in it, or the stash
    /// taken out again. (The note of it stays until the next commit.)
    laid: Option<String>,
    /// A merge, a rebase, a cherry-pick, a revert or `git am` is not over.
    halfway: bool,
    /// What it put away for as long as that lasts (`--autostash`).
    put_off: Option<String>,
    /// The stash, the newest entry last.
    stash: Vec<String>,
}

impl Stand {
    fn of(root: &Path) -> Self {
        const HALFWAY: &[&str] = &["MERGE_HEAD", "SQUASH_MSG", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply"];
        let dir = own_dir(root);
        let names: HashSet<String> = fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let id = |t: &str| Some(t.trim()).filter(|t| t.len() >= 40 && t.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_string);
        let noted = |name: &str| fs::read_to_string(dir.join(name)).ok().and_then(|t| id(&t));
        let halfway = HALFWAY.iter().any(|n| names.contains(*n));
        let put_off = if halfway { ["MERGE_AUTOSTASH", "rebase-merge/autostash", "rebase-apply/autostash"].iter().find_map(|n| noted(n)) } else { None };
        // (Worktrees have one stash together.)
        let list = fs::read(super::reach::git_dir(root).join("logs").join("refs").join("stash")).unwrap_or_default();
        let stash: Vec<String> = String::from_utf8_lossy(&list).lines().filter_map(|l| id(l.split(' ').nth(1)?)).collect();
        let log = fs::read(dir.join("logs").join("HEAD")).unwrap_or_default();
        let (log, head) = (log.len(), stands_on(&log));
        let laid = if names.contains("AUTO_MERGE") { noted("AUTO_MERGE") } else { None };
        Self { log, head, laid, halfway, put_off, stash }
    }

    /// What of it changes when Git brings files, lays them there or puts them away.
    fn mark(&self) -> String {
        format!("{:?}", (&self.head, &self.laid, self.halfway, self.stash.last()))
    }

    /// The entry with this number. (The newest one is 0.)
    fn entry(&self, n: usize) -> Option<&String> {
        self.stash.iter().rev().nth(n)
    }
}

/// The commit the last line of such a log leads to.
fn stands_on(log: &[u8]) -> Option<String> {
    let last = log.split(|b| *b == b'\n').rfind(|l| !l.is_empty())?;
    String::from_utf8_lossy(last).split(' ').nth(1).map(str::to_string)
}

fn run_git(root: &Path, args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = crate::coding::git::command(root);
    cmd.arg("-C").arg(root).args(args).stdin(std::process::Stdio::null());
    cmd.output().ok()
}

/// What Git answers in a repository's folder; nothing when it refuses.
fn ask_git(root: &Path, args: &[&str]) -> Option<String> {
    run_git(root, args).filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The files it names (with `-z`), as [`key`]s.
fn listed_by_git(root: &Path, args: &[&str]) -> HashSet<String> {
    let base = key(root);
    ask_git(root, args).unwrap_or_default().split('\0').filter(|n| !n.is_empty()).map(|n| format!("{base}/{}", n.to_lowercase())).collect()
}

/// The files that are not as the tree `rev` has them.
fn other_than(root: &Path, rev: &str) -> HashSet<String> {
    // (Files in a submodule belong to that repository.)
    listed_by_git(root, &["diff", "--name-only", "-z", "--no-renames", "--ignore-submodules=dirty", rev])
}

/// Which of `names` lie here as Git makes them out of HEAD and an entry of the
/// stash, or wait with its version for somebody to settle a conflict.
fn out_of_entry(root: &Path, entry: &str, names: HashSet<String>) -> HashSet<String> {
    // (1: with a conflict in it.)
    let merged = run_git(root, &["merge-tree", "--write-tree", &format!("--merge-base={entry}^1"), "HEAD", entry]).filter(|o| matches!(o.status.code(), Some(0 | 1)));
    let Some(tree) = merged.and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(str::to_string)) else { return HashSet::new() };
    let other = other_than(root, tree.trim());
    let base = key(root);
    // `100644 <id> 3`, and of a tree `100644 blob <id>`; then a tab and the name.
    let ids = |args: &[&str], at: usize, stage: Option<&str>| -> HashSet<(String, String)> {
        let one = |l: &str| {
            let (head, name) = l.split_once('\t')?;
            let words: Vec<&str> = head.split(' ').collect();
            stage.is_none_or(|s| words.get(2) == Some(&s)).then_some((format!("{base}/{}", name.to_lowercase()), words.get(at)?.to_string()))
        };
        ask_git(root, args).unwrap_or_default().split('\0').filter_map(one).collect()
    };
    let waits = ids(&["ls-files", "-u", "-z"], 1, Some("3"));
    let its = if waits.is_empty() { HashSet::new() } else { ids(&["ls-tree", "-r", "-z", entry], 2, None) };
    names.into_iter().filter(|n| !other.contains(n) || waits.iter().any(|w| w.0 == *n && its.contains(w))).collect()
}

/// The files in the newest stash, when it was made since `began`.
fn new_stash(root: &Path, began: SystemTime) -> HashSet<String> {
    let made = ask_git(root, &["log", "-g", "-1", "--format=%ct", "refs/stash", "--"]).and_then(|t| t.trim().parse::<u64>().ok());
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
    /// What it laid into the folder and committed nowhere: a merge that stopped
    /// half-way, the owner's own work out of the stash. In front the tree that
    /// has the files as they are to be; empty when Git cannot tell.
    laid: Vec<(String, HashSet<String>)>,
    /// What it put away, to bring it back itself once the merge is over.
    put_off: HashSet<String>,
    halfway: bool,
    /// The commit the command has started from, when it stands on another now.
    from: Option<String>,
}

/// ... since it stood like `before`. `manner`: what the command does with the
/// stash; `unsaved`: what the owner had not committed then.
fn by_git(root: &Path, before: &Stand, manner: Manner, unsaved: &HashSet<String>) -> Moved {
    /// The tree without files, for a repository that has just begun.
    const EMPTY: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    const ALL: &str = "--diff-filter=ACDMRT";
    let now = Stand::of(root);
    let log = fs::read(own_dir(root).join("logs").join("HEAD")).unwrap_or_default();
    let new = match log.split_at_checked(before.log) {
        Some((old, new)) if stands_on(old) == before.head => String::from_utf8_lossy(new).into_owned(),
        // `git gc`, which a pull may start by itself, has thrown old lines away.
        _ => {
            let text = String::from_utf8_lossy(&log);
            let lines: Vec<&str> = text.lines().collect();
            let stood = |l: &str, n: usize| l.split(' ').nth(n).is_some_and(|id| before.head.as_deref() == Some(id));
            let from = lines.iter().rposition(|l| stood(l, 1)).map(|i| i + 1).or_else(|| lines.iter().position(|l| stood(l, 0)));
            from.map(|i| lines[i..].join("\n")).unwrap_or_default()
        }
    };
    let steps: Vec<(&str, &str, &str)> = new
        .lines()
        .filter_map(|l| {
            let (head, what) = l.split_once('\t').unwrap_or((l, ""));
            let mut ids = head.split(' ').map(|id| if id.bytes().all(|b| b == b'0') { EMPTY } else { id }).filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()));
            Some((ids.next()?, ids.next()?, what))
        })
        .collect();
    let between = |was: &str, is: &str, kinds: &str| if was == is { HashSet::new() } else { listed_by_git(root, &["diff-tree", "-r", "-z", "--no-renames", "--name-only", kinds, was, is]) };
    let mut out = Moved { halfway: now.halfway, from: steps.first().map(|s| s.0.to_string()), ..Default::default() };
    if let (Some(first), Some(last)) = (steps.first(), steps.last()) {
        out.theirs = between(first.0, last.1, ALL);
    }
    // (A merge that is committed brings what others wrote.)
    // What `git am` commits is a patch somebody gave it; but one that has
    // stopped goes on from what it has done.
    for (was, is, _) in steps.iter().filter(|(_, _, what)| what.starts_with("commit") && !what.starts_with("commit (merge)") || what.starts_with("am") && !now.halfway).take(20) {
        let gone = between(was, is, "--diff-filter=D");
        out.ours.extend(between(was, is, "--diff-filter=ACMRT"));
        out.theirs.retain(|p| !out.ours.contains(p) && !gone.contains(p));
    }
    // Half-way, or with something out of the stash, no commit tells what Git
    // brought. (It also notes the tree of a merge it then refuses, because
    // files here were changed: then none is as in there.)
    let is_there = |tree: &str, names: &HashSet<String>| {
        let other = other_than(root, tree);
        names.iter().any(|n| !other.contains(n))
    };
    // Work the owner had put away, with the files in it. (What was put off comes
    // back in the same way once the merge is over.)
    let gone = before.stash.iter().filter(|s| !now.stash.contains(s)).chain(before.put_off.iter().filter(|s| now.put_off.as_ref() != Some(*s)));
    let mut work: Vec<(&String, HashSet<String>)> = gone.take(4).map(|s| (s, between(&format!("{s}^1"), s, ALL))).collect();
    // One that is still there may have been taken out as well. What the same line
    // has put away lies in front of it then, if there was anything to put away: so
    // the number alone does not tell which one it was, but the files do.
    if let Some(n) = manner.unstashes {
        for s in (n.saturating_sub(manner.stashes)..=n).filter_map(|i| before.entry(i)).filter(|s| now.stash.contains(s)).take(4) {
            let names = between(&format!("{s}^1"), s, ALL);
            let names = if manner.stashes > 0 { out_of_entry(root, s, names) } else { names };
            if manner.stashes == 0 || !names.is_empty() {
                work.push((s, names));
            }
        }
    }
    if let Some(tree) = now.laid.as_ref().filter(|t| before.laid.as_ref() != Some(*t)) {
        let mut names = between("HEAD", tree, ALL);
        if now.halfway || is_there(tree, &names) {
            // Out of a stash the same line has made comes what a script changed
            // before it, too: only what was the owner's before is his.
            names.retain(|n| now.halfway || unsaved.contains(n) || work.iter().any(|(_, its)| its.contains(n)));
            out.laid.push((tree.clone(), names));
        }
    }
    // `git merge --abort`: what it had laid there it takes away again.
    if let Some(tree) = before.laid.as_ref().filter(|_| before.halfway && now.laid != before.laid) {
        out.theirs.extend(between(steps.first().map_or("HEAD", |s| s.0), tree, ALL));
    }
    for (s, names) in work {
        let mut back = names.is_empty() || out.laid.iter().any(|(_, known)| names.is_subset(known));
        if !back {
            // (An older Git makes no note, and none is left once it is committed.)
            let tree = ask_git(root, &["merge-tree", "--write-tree", &format!("--merge-base={s}^1"), "HEAD", s]).unwrap_or_default();
            let tree = tree.trim();
            // An entry may also have been thrown away, or an apply refused.
            back = manner.unstashes.is_some() && !now.stash.contains(s) || !tree.is_empty() && is_there(tree, &names);
            if back {
                out.laid.push((tree.to_string(), names));
            }
        }
        if back {
            // Files that were in no commit yet are kept apart.
            out.laid.push((String::new(), listed_by_git(root, &["ls-tree", "-r", "-z", "--name-only", &format!("{s}^3")])));
        }
    }
    if let Some(s) = now.put_off.as_ref().filter(|_| now.put_off != before.put_off) {
        out.put_off = between(&format!("{s}^1"), s, ALL);
    }
    out
}

/// Whether the command has made this repository.
fn is_new_repo(root: &Path, began: SystemTime) -> bool {
    // (File systems keep their own time, a tick behind.)
    fs::metadata(root.join(".git")).and_then(|m| m.created()).is_ok_and(|t| t + Duration::from_millis(50) >= began)
}

/// What Git has to say about files of any repository, asked once for each.
struct Git<'a> {
    before: &'a HashMap<String, Stand>,
    began: SystemTime,
    manner: Manner,
    unsaved: &'a HashSet<String>,
    done: HashMap<PathBuf, Moved>,
    /// The files that are not as a tree has them, by repository and tree.
    other: HashMap<(PathBuf, String), HashSet<String>>,
    stashed: HashMap<PathBuf, HashSet<String>>,
    /// How long it was waited for another Git to be through.
    waited: Duration,
}

impl<'a> Git<'a> {
    fn new(before: &'a HashMap<String, Stand>, began: SystemTime, manner: Manner, unsaved: &'a HashSet<String>) -> Self {
        Self { before, began, manner, unsaved, done: HashMap::new(), other: HashMap::new(), stashed: HashMap::new(), waited: Duration::ZERO }
    }

    fn root(f: &Seen) -> Option<PathBuf> {
        f.path.parent().and_then(git_root)
    }

    fn moved(&mut self, f: &Seen) -> Option<&Moved> {
        let root = Self::root(f)?;
        let (stands, began, manner, unsaved) = (self.before, self.began, self.manner, self.unsaved);
        Some(self.done.entry(root).or_insert_with_key(|r| match stands.get(&key(r)) {
            Some(before) => by_git(r, before, manner, unsaved),
            // The command has made it: then all that is in it Git has brought.
            None if is_new_repo(r, began) => by_git(r, &Stand::default(), manner, unsaved),
            // Nobody has looked at it before: nothing tells what is new there.
            None => Moved::default(),
        }))
    }

    /// What became of it is Git's own doing.
    fn did(&mut self, f: &Seen) -> bool {
        self.moved(f).is_some_and(|m| m.put_off.contains(&f.key) || m.theirs.contains(&f.key) || m.laid.iter().any(|(_, n)| n.contains(&f.key)))
    }

    /// The tree that has it as Git left it.
    fn tree(&mut self, f: &Seen) -> String {
        self.moved(f).and_then(|m| m.laid.iter().find(|(_, n)| n.contains(&f.key))).map_or_else(|| "HEAD".to_string(), |(tree, _)| tree.clone())
    }

    /// Nothing was done to it since Git was through with it.
    fn left_it_so(&mut self, f: &Seen) -> bool {
        let tree = self.tree(f);
        tree.is_empty() || !self.is_other(f, &tree)
    }

    /// Git has only put away what was changed in it, for as long as a merge
    /// takes.
    fn put_off(&mut self, f: &Seen) -> bool {
        self.moved(f).is_some_and(|m| m.put_off.contains(&f.key))
    }

    /// The command committed it, but not to the branch that is checked out
    /// now: it is not here, and Git has it.
    fn has_it_elsewhere(&mut self, f: &Seen) -> bool {
        self.moved(f).is_some_and(|m| m.ours.contains(&f.key)) && !self.is_changed(f)
    }

    /// It is not as the tree `rev` has it.
    fn is_other(&mut self, f: &Seen, rev: &str) -> bool {
        let Some(root) = Self::root(f) else { return false };
        self.other.entry((root, rev.to_string())).or_insert_with_key(|(root, rev)| other_than(root, rev)).contains(&f.key)
    }

    /// It is not as it was committed last.
    fn is_changed(&mut self, f: &Seen) -> bool {
        self.is_other(f, "HEAD")
    }

    /// Git has only put what the owner had not committed in it (`was`) and the
    /// committed version together: no line of it comes from elsewhere, and none
    /// of his is missing. What nobody has kept the text of cannot be told apart.
    fn is_merged(&mut self, f: &Seen, was: Option<&[u8]>, is: Option<&[u8]>) -> bool {
        const MARKS: [&str; 4] = ["<<<<<<< ", "=======", ">>>>>>> ", BASE];
        /// `merge.conflictStyle=diff3`: from here to the next mark stands what both
        /// sides have changed.
        const BASE: &str = "|||||||";
        /// (With the line ends of this folder; they are not compared.)
        fn lines(t: &str) -> HashSet<&str> {
            t.lines().map(str::trim_end).collect()
        }
        let (Some((root, inner)), Some(was), Some(is)) = (Self::place(f), was, is) else { return true };
        let from = self.moved(f).and_then(|m| m.from.clone()).unwrap_or_else(|| "HEAD".to_string());
        let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
        let at = |rev: &str| ask_git(&root, &["cat-file", "--filters", &format!("{rev}:{inner}")]).unwrap_or_default();
        let (was, is, old, new) = (text(was), text(is), at(&from), at("HEAD"));
        let (was, old, new) = (lines(&was), lines(&old), lines(&new));
        let (mut has, mut in_base) = (HashSet::new(), false);
        for l in is.lines().map(str::trim_end) {
            if MARKS.iter().any(|m| l.starts_with(m)) {
                in_base = l.starts_with(BASE);
            } else if in_base && old.contains(l) {
                continue;
            } else if !was.contains(l) && !new.contains(l) {
                return false;
            }
            has.insert(l);
        }
        // (What others took out of it goes.)
        was.iter().all(|l| has.contains(l) || old.contains(l) && !new.contains(l))
    }

    /// Its repository, and its name there.
    fn place(f: &Seen) -> Option<(PathBuf, String)> {
        let root = Self::root(f)?;
        let inner = f.path.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
        Some((root, inner))
    }

    /// The command laid it into the stash: nothing is lost.
    fn stashed(&mut self, f: &Seen) -> bool {
        let Some(root) = Self::root(f) else { return false };
        let began = self.began;
        self.stashed.entry(root).or_insert_with_key(|r| new_stash(r, began)).contains(&f.key)
    }

    /// A file Git changed as well, and which is not as Git left it: it becomes
    /// that again.
    fn put_right(&mut self, f: &Seen) -> bool {
        let Some((root, inner)) = Self::place(f) else { return false };
        // Without the program the project has for it, it would come out in the
        // form Git keeps it in (encrypted, say). What was there before is better.
        if crate::coding::git::needs_own_program(&root, &inner) {
            return false;
        }
        let tree = self.tree(f);
        let mut cmd = crate::coding::git::command(&root);
        cmd.arg("-C").arg(&root).arg("--literal-pathspecs");
        if tree == "HEAD" {
            cmd.args(["checkout", "HEAD"]);
        } else {
            cmd.args(["restore", "--worktree"]).arg(format!("--source={tree}"));
            // What a merge brought waits for its commit, and there it has to be
            // right, too; a file with a conflict waits there with both sides.
            let both_sides = || ask_git(&root, &["--literal-pathspecs", "ls-files", "-u", "-z", "--", &inner]).is_none_or(|t| !t.is_empty());
            if self.moved(f).is_some_and(|m| m.halfway) && !both_sides() {
                cmd.arg("--staged");
            }
        }
        cmd.arg("--").arg(&inner).stdin(std::process::Stdio::null());
        // An editor, or another Git, has the index for itself for a moment.
        let taken = own_dir(&root).join("index.lock");
        while !cmd.output().is_ok_and(|o| o.status.success()) {
            if self.waited >= LONGEST_WAITING || !taken.exists() {
                // What is in the file can be had without the index.
                let text = run_git(&root, &["cat-file", "--filters", &format!("{tree}:{inner}")]).filter(|o| o.status.success());
                return text.is_some_and(|o| f.path.parent().is_some_and(|d| fs::create_dir_all(d).is_ok()) && fs::write(&f.path, o.stdout).is_ok());
            }
            std::thread::sleep(Duration::from_millis(100));
            self.waited += Duration::from_millis(100);
        }
        true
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
    /// What its command does, noted while it runs.
    diary: Mutex<Option<Arc<Mutex<Diary>>>>,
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

    pub(super) fn follow(&self, diary: Arc<Mutex<Diary>>) {
        *lock(&self.diary) = Some(diary);
    }

    /// What its command has done until now; `None`: nobody noted it.
    fn did_so_far(&self) -> Option<Diary> {
        let diary = lock(&self.diary).clone()?;
        let so_far = lock(&diary).clone();
        so_far.told()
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
    /// It is config.json: see `net::wrote_settings`.
    settings: bool,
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
    LetGo { key: k, from, settings: super::net::is_settings(path) }
}

impl Drop for LetGo {
    fn drop(&mut self) {
        if self.settings {
            super::net::wrote_settings();
        }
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
    /// Not at all: when something becomes of it, that can only be told.
    Not,
    /// Nor that: only its size and its time are known, for there was no room to
    /// look at more of it.
    Noted,
}

impl Way {
    /// Writes the file to `to`, as it was.
    fn write(self, to: &Path) -> bool {
        if !to.parent().is_some_and(|d| fs::create_dir_all(d).is_ok()) {
            return false;
        }
        match self {
            Way::Text(t) => fs::write(to, &*t).is_ok(),
            Way::Open(held) => {
                // Beside it first: it is there whole or not at all, and a name
                // that only waits for our own hand to open is free then.
                let beside = to.with_file_name(format!("{}.puni", to.file_name().unwrap_or_default().to_string_lossy()));
                let copied = content_of(&held).is_some_and(|mut from| File::create(&beside).and_then(|mut out| std::io::copy(&mut from, &mut out)).is_ok());
                drop(held);
                let done = copied && fs::rename(&beside, to).is_ok();
                if !done {
                    let _ = fs::remove_file(&beside);
                }
                done
            }
            Way::Not | Way::Noted => false,
        }
    }
}

/// What became of a file that was there before.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Became {
    Same,
    Gone,
    Other,
}

/// A file as it was before a command.
struct Kept {
    file: Seen,
    how: Way,
    /// NTFS' number of it: under that it is found wherever it was moved.
    id: Option<u64>,
    /// What closes it.
    by: usize,
    /// It is open under its own name: then none can be renamed over it, and the
    /// folder it lies in cannot be moved.
    in_the_way: bool,
    /// Once the command is over: see [`Files::last_touch`].
    last: Option<SystemTime>,
}

impl Kept {
    /// `how`: where only deleting is forbidden, a change is no concern.
    fn became(&self, how: How) -> Became {
        // Deleted in the old way of Windows it bears its name until we let go of it.
        let goes = || matches!(&self.how, Way::Open(f) if self.in_the_way && is_deleted(f, true)) && open(&self.file.path, 7, 0).is_none();
        // (One that nobody could open is changed by whoever has it open, and one in
        // the cloud from elsewhere.)
        let counts = matches!(how, How::Write | How::Outside) && (!matches!(self.how, Way::Not) || self.id.is_some() && !self.file.away);
        match fs::symlink_metadata(&self.file.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Became::Gone,
            _ if goes() => Became::Gone,
            Ok(now) if counts && (now.len() != self.file.size || now.modified().ok() != self.file.time) => Became::Other,
            _ => Became::Same,
        }
    }

    /// It is somewhere, under another name: moved, not deleted.
    fn lives(&self) -> bool {
        match &self.how {
            Way::Open(f) => !is_deleted(f, self.in_the_way),
            _ => self.id.is_some_and(|id| lives_on(&self.file.path, id)),
        }
    }

    /// Whether the file at `path` holds what this one did.
    fn is_in(&self, path: &Path) -> bool {
        match &self.how {
            Way::Text(t) => fs::read(path).is_ok_and(|now| now == **t),
            Way::Open(f) => hold_the_same(f, path),
            // (Then it can only be the file itself.)
            Way::Not | Way::Noted => self.id.is_some() && sight_of(path).as_ref().and_then(id_of) == self.id,
        }
    }

    /// Something was written into the very file that is only held open: what it
    /// held before is lost.
    fn is_written_over(&self) -> bool {
        matches!(self.how, Way::Open(_)) && open(&self.file.path, 7, 0).as_ref().and_then(id_of) == self.id
    }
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

/// ... and the number of the file, if it was read before and has not changed since.
fn known_text(f: &Seen) -> Option<(Arc<Vec<u8>>, Option<u64>)> {
    let mut texts = lock(&TEXTS);
    let t = texts.as_mut()?.get_mut(&f.key).filter(|t| t.size == f.size && t.time == f.time)?;
    t.used = Instant::now();
    Some((t.text.clone(), t.id))
}

/// `large`: it is only held open, which outlives its name; `near`: folders of
/// its drive, see [`aloof`]; `free`: a build or Git is at work and must not find
/// it in its way. `old`: it was seen a while ago and may be another file by now,
/// the owner's newest one.
fn keep(f: &Seen, by: usize, large: bool, old: bool, free: bool, near: &[PathBuf]) -> Option<Kept> {
    let mut f = f.clone();
    if f.away {
        // To remember it would fetch it: that it is gone can be told all the same.
        let id = sight_of(&f.path).as_ref().and_then(id_of);
        return Some(Kept { file: f, how: Way::Not, id, by, in_the_way: false, last: None });
    }
    if old {
        let now = fs::metadata(&f.path).ok()?;
        (f.size, f.time) = (now.len(), now.modified().ok());
    }
    let kept = |how, id| Some(Kept { file: f.clone(), how, id, by, in_the_way: false, last: None });
    if large {
        if let Some(file) = aloof(&f.path, near) {
            let id = id_of(&file);
            return kept(Way::Open(file), id);
        }
        // (A drive without second names, or no right to give one. When not even
        // this can be had, a program keeps it to itself: that may end.)
        let Some(file) = open(&f.path, 7, 0) else { return kept(Way::Not, None).filter(|k| k.file.path.exists()) };
        let id = id_of(&file);
        // Open under its own name it cannot be replaced or made anew, and the build
        // would fail: there what becomes of it is only told.
        if free {
            return kept(Way::Not, id);
        }
        return kept(Way::Open(file), id).map(|k| Kept { in_the_way: true, ..k });
    }
    if let Some((text, id)) = known_text(&f) {
        return kept(Way::Text(text), id);
    }
    let mut file = open(&f.path, 7, 0)?;
    let mut text = Vec::with_capacity(f.size as usize);
    std::io::Read::read_to_end(&mut file, &mut text).ok()?;
    let (text, id) = (Arc::new(text), id_of(&file));
    lock(&TEXTS).get_or_insert_with(HashMap::new).insert(f.key.clone(), Text { size: f.size, time: f.time, text: text.clone(), id, used: Instant::now() });
    kept(Way::Text(text), id)
}

/// What is known of a file nobody has the time or the room to look at: from the
/// look, or because it was read a while ago.
fn noted(f: &Seen, by: usize) -> Kept {
    let (how, id) = known_text(f).map_or((Way::Noted, None), |(text, id)| (Way::Text(text), id));
    Kept { file: f.clone(), how, id, by, in_the_way: false, last: None }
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

/// Whether an open file was deleted, wherever it had been moved before. `named`:
/// it is open under its own name, and may still bear that until it is closed.
#[cfg(windows)]
fn is_deleted(file: &File, named: bool) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO};
    let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle() as _, FileStandardInfo, &mut info as *mut _ as *mut core::ffi::c_void, std::mem::size_of::<FILE_STANDARD_INFO>() as u32) } != 0;
    ok && (info.NumberOfLinks == 0 || named && info.DeletePending)
}

/// Opens a file so that it outlives its name and nobody notices: it can be
/// written, deleted and replaced, the folder above it moved, and who wants it
/// for himself alone gets it. An open file cannot be replaced by renaming, which
/// is how many tools save, and stays where it was when an older Node deletes
/// it: a build would fail. So it is opened by a second name (a hard link) that
/// is gone at once, and only to be looked at. `near`: where that may stand for
/// a moment, best where nobody watches for new files.
#[cfg(windows)]
fn aloof(path: &Path, near: &[PathBuf]) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
    };
    if is_remote(path) {
        return None;
    }
    let name = format!("puni-{}", uuid::Uuid::new_v4().simple());
    let second = near.iter().map(PathBuf::as_path).chain(path.parent()).map(|d| d.join(&name)).find(|n| fs::hard_link(path, n).is_ok())?;
    let file = sight_of(&second);
    // Gone at once, though it is open, and though the file may be read-only.
    let how = FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE };
    let size = std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32;
    let gone = fs::OpenOptions::new().access_mode(DELETE).share_mode(7).open(&second).is_ok_and(|h| {
        let done = unsafe { SetFileInformationByHandle(h.as_raw_handle() as _, FileDispositionInfoEx, &how as *const _ as *const core::ffi::c_void, size) };
        done != 0
    });
    if !gone {
        drop(file);
        let _ = fs::remove_file(&second);
        return None;
    }
    file
}

/// Opens a file or a folder only to look at what Windows knows of it, whoever
/// has it open. What lies in the cloud stays there.
#[cfg(windows)]
fn sight_of(path: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // Its attributes; folders, too, and nothing is fetched.
    fs::OpenOptions::new().access_mode(0x80).share_mode(7).custom_flags(0x0200_0000 | 0x0010_0000).open(path).ok()
}

/// An open file once more, to read it from its beginning, whatever became of
/// its name.
#[cfg(windows)]
fn content_of(file: &File) -> Option<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::ReOpenFile;
    let h = unsafe { ReOpenFile(file.as_raw_handle() as _, GENERIC_READ, 7, 0) };
    (h != INVALID_HANDLE_VALUE).then(|| unsafe { File::from_raw_handle(h as _) })
}

/// Whether the file at `path` holds the same as an open one.
fn hold_the_same(file: &File, path: &Path) -> bool {
    use std::io::{BufRead, BufReader};
    let (Some(a), Some(b)) = (content_of(file), open(path, 7, 0)) else { return false };
    if a.metadata().ok().map(|m| m.len()) != b.metadata().ok().map(|m| m.len()) {
        return false;
    }
    let (mut a, mut b) = (BufReader::with_capacity(1 << 16, a), BufReader::with_capacity(1 << 16, b));
    loop {
        let (Ok(x), Ok(y)) = (a.fill_buf(), b.fill_buf()) else { return false };
        let n = x.len().min(y.len());
        if n == 0 {
            return x.len() == y.len();
        }
        if x[..n] != y[..n] {
            return false;
        }
        a.consume(n);
        b.consume(n);
    }
}

/// Whether the file with this number is still somewhere on the drive of `near`,
/// under another name: moved, not deleted. The recycle bin is such a place: it
/// is mostly the owner who puts files there.
fn lives_on(near: &Path, id: u64) -> bool {
    place_of(near, id).is_some_and(|p| !p.contains("$extend"))
}

/// Where the file with this number is on the drive of `near`, in small letters.
#[cfg(windows)]
fn place_of(near: &Path, id: u64) -> Option<String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::*;
    let folder = near.ancestors().find_map(|p| open(p, 7, FILE_FLAG_BACKUP_SEMANTICS))?;
    let mut wanted: FILE_ID_DESCRIPTOR = unsafe { std::mem::zeroed() };
    wanted.dwSize = std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32;
    wanted.Type = FileIdType;
    wanted.Anonymous.FileId = id as i64;
    let h = unsafe { OpenFileById(folder.as_raw_handle() as _, &wanted, FILE_READ_ATTRIBUTES, 7, std::ptr::null(), 0) };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let file = unsafe { File::from_raw_handle(h as _) };
    let mut name = [0u16; 1024];
    let n = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle() as _, name.as_mut_ptr(), name.len() as u32, 0) } as usize;
    (n > 0).then(|| String::from_utf16_lossy(&name[..n.min(1024)]).to_lowercase())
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
fn is_deleted(_file: &File, _named: bool) -> bool {
    false
}

#[cfg(not(windows))]
fn aloof(_path: &Path, _near: &[PathBuf]) -> Option<File> {
    None
}

#[cfg(not(windows))]
fn sight_of(_path: &Path) -> Option<File> {
    None
}

#[cfg(not(windows))]
fn content_of(_file: &File) -> Option<File> {
    None
}

#[cfg(not(windows))]
fn place_of(_near: &Path, _id: u64) -> Option<String> {
    None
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
    /// It only looks, or opens something for a person. Nothing is let go of for
    /// it: what is held is held from somebody else, who still runs.
    pub(super) looks: bool,
    /// Which entry it takes out of the stash (`pop`, `apply`); the newest is 0.
    pub(super) unstashes: Option<usize>,
    /// How often it puts something into the stash before that.
    pub(super) stashes: usize,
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
    /// How the repositories stood, by their [`key`].
    stands: HashMap<String, Stand>,
    /// New files are looked for afterwards.
    compares: bool,
    kept: Vec<Kept>,
    /// What the owner had not committed yet, when Git changes files: it throws
    /// such things away when it is told to, or puts them away and back.
    unsaved: HashSet<String>,
    began: SystemTime,
    /// What the command and all it started did, and when: a file that came while
    /// they did nothing, or a larger one than they wrote, is somebody else's.
    pub(super) diary: Option<Diary>,
    /// What other commands let go of for this one.
    lent: Option<Lent>,
    /// The owner's lines of which not every file could be held, and how many that
    /// are, if anybody could count them.
    pub(super) more: Vec<(String, Option<usize>)>,
    /// It has `kept` since [`Files::save_copies`].
    journal: Option<Journal>,
}

/// The folder a file is missing from, and what is missing there: the file, or
/// a folder it lay in.
fn missing_from(path: &Path) -> Option<(&Path, &Path)> {
    path.ancestors().find_map(|p| Some((p.parent().filter(|d| d.is_dir())?, p)))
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

/// Who changed a file or took it away. Only what is certain to be somebody
/// else's doing stays: in doubt the rule holds, and nothing gets lost by that.
/// Of several verdicts the last one counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Whose {
    Others,
    /// The command, or the owner: it is undone, and he is told so.
    Either,
    /// The command, or one beside it that was let at the same files.
    Its,
}

/// What is known of the time a command ran, and where things go now.
struct Meanwhile<'a> {
    /// Files that are there now and were not before.
    new: Vec<&'a Seen>,
    /// Only tools ran, nothing that was written for this project.
    tools: bool,
    /// What those did that were let at the files beside it; `None`: nobody
    /// noted it.
    beside: Vec<Option<Diary>>,
    /// The folder for what must not stay where it is, made with the first file.
    aside: LazyCell<PathBuf>,
}

/// What it takes at least to write `is` where `was` stood: every byte that is
/// another one in its place. And what it takes to save it as a whole, as nearly
/// every program does; one that adds something at the end writes only that.
fn takes(was: &[u8], is: &[u8]) -> (u64, u64) {
    let least = is.len() - was.iter().zip(is).filter(|(a, b)| a == b).count();
    let whole = if is.starts_with(was) || was.starts_with(is) { least } else { is.len() };
    (least as u64, whole as u64)
}

/// When what a file holds was written: what was moved to its place bears the
/// time of its original, and that says nothing.
fn written(now: &fs::Metadata, began: SystemTime, last: Option<SystemTime>) -> Option<SystemTime> {
    now.modified().ok().filter(|t| *t >= began && last.is_some_and(|last| *t <= last))
}

/// What the notes of a command that `began` then say of a change to a file.
/// `last`: when it was touched last, as far as that can be trusted; `written`:
/// see there; `least`, `whole`: see [`takes`]; `tools`: nothing else ran.
fn verdict(diary: &Diary, began: SystemTime, last: Option<SystemTime>, written: Option<SystemTime>, (least, whole): (u64, u64), tools: bool) -> Whose {
    let counted = copies_are_counted();
    let Some(last) = last.filter(|t| diary.knows(*t)) else {
        return if counted && diary.total().bytes < whole { Whose::Either } else { Whose::Its };
    };
    let did = diary.during(written.unwrap_or(began), last);
    // (A linker writes in ways that are not counted.)
    let less = counted && !tools && written.is_some() && diary.during(began, last).bytes < least;
    if did.acts == 0 || less {
        Whose::Others
    } else if counted && did.bytes < whole {
        Whose::Either
    } else {
        Whose::Its
    }
}

/// Who changed a file nobody holds and a command has to leave alone all the
/// same: config.json. `was`, `is`: what it held at `began` and holds now, if it
/// is there; `diary`: what the command has done, if somebody noted it. Programs
/// save such a file as a whole; `sure`: that is taken for certain. (One that wants
/// to stay unseen may write into the middle of it.)
pub(super) fn who_wrote(path: &Path, was: &[u8], is: Option<&[u8]>, began: SystemTime, diary: Option<&Diary>, sure: bool) -> Whose {
    let Some(diary) = diary else { return Whose::Either };
    let whose = match (is, fs::metadata(path)) {
        (Some(is), Ok(now)) => {
            let last = touched(path).filter(|t| *t >= began);
            let (when, least, all) = (written(&now, began, last), takes(was, is).0, is.len() as u64);
            // A server that waits for somebody stirs all the time and writes
            // nothing, or a line now and then.
            let did = when.zip(last).filter(|(_, last)| copies_are_counted() && diary.knows(*last)).map(|(when, last)| diary.during(when, last));
            if did.is_some_and(|d| d.writes == 0 || sure && d.bytes < all) {
                Whose::Others
            } else {
                verdict(diary, began, last, when, (least, all), false)
            }
        }
        // (When the folder was changed last says nothing: PUNI is at work there.)
        _ if diary.during(began, SystemTime::now()).acts == 0 => Whose::Others,
        _ => Whose::Either,
    };
    if diary.elsewhere { whose.max(Whose::Either) } else { whose }
}

/// What became of a file that was not to be there, not to be gone or not to be
/// changed.
pub(super) struct Undone {
    pub(super) violation: Violation,
    /// For the owner.
    pub(super) notice: String,
    /// The command did it, as far as that can be told. Else it may have been the
    /// owner: no rule was broken for sure.
    pub(super) its: bool,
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
        // (What the owner allowed this one is not closed for it: that it gets.)
        let lent = Lent::to(&files.held, &folders, |said| !manner.looks && (manner.free || manner.git || !files.closed.iter().any(|c| c.said == said)));
        files.lent = Some(lent).filter(|l| !l.0.is_empty());
        files
    }

    /// What it keeps closed, where and how, and from what command. Nothing once
    /// it has let go.
    pub(super) fn keeps(&self) -> Option<(Vec<Closed>, Vec<PathBuf>, Manner, String)> {
        let holds = self.before.is_some() || !lock(&self.held.slots).is_empty();
        holds.then(|| (self.closed.clone(), self.elsewhere.clone(), self.manner, self.command.clone()))
    }

    /// Holds the same once more, for programs the command left running: they
    /// are no build and no checkout, but may be the project's own. Nothing when
    /// no rule closes any.
    pub(super) fn same_again(&self) -> Option<impl FnOnce() -> Self + Send + 'static> {
        let (closed, project, elsewhere, workspace) = (self.closed.clone(), self.project.clone(), self.elsewhere.clone(), self.workspace.clone());
        let manner = Manner { own: self.manner.own, ..Manner::default() };
        (!closed.is_empty()).then_some(move || {
            let mut files = Self::hold(closed, &[], &project, &elsewhere, &workspace, manner);
            files.save_copies();
            files
        })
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
        let mut files = Self { project: project.clone(), elsewhere: elsewhere.to_vec(), workspace: workspace.to_path_buf(), manner, command: String::new(), held, names: Vec::new(), before: None, stands: HashMap::new(), compares: false, kept: Vec::new(), unsaved: HashSet::new(), began: SystemTime::now(), diary: None, lent: None, more: Vec::new(), journal: None, closed };
        if files.closed.is_empty() {
            return files;
        }
        let home = Home::new(&project.to_string_lossy());
        let gone = files.closed.iter().position(|c| c.how == How::Gone && !c.data).or_else(|| files.closed.iter().position(|c| c.how == How::Gone));
        files.compares = gone.is_some() || files.closed.iter().any(|c| c.how == How::Create || c.how == How::Outside && !c.leaves_new() || c.how == How::Write && c.patterns[0].may_be_folder(project) && !c.targets(&home)[0].spares_new);
        // What is compared afterwards has to be seen as it is now.
        let fresh = files.compares || manner.git || manner.free;
        let same = format!("{}\n{:?}", key(project), files.closed.iter().map(|c| (c.how, &c.said, &c.patterns)).collect::<Vec<_>>());
        let last = lock(&LAST).as_ref().filter(|(k, at, l)| *k == same && if l.complete { !fresh && l.rest.is_empty() && at.elapsed() < FRESH } else { at.elapsed() < if l.all.len() < SMALL { FRESH } else { LARGE } }).map(|(_, _, l)| l.clone());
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
        let looks = || std::iter::once(&*found).chain(&others);
        let mut left: Vec<usize> = (0..files.closed.len()).map(|i| looks().filter_map(|l| l.left.get(i)).sum::<usize>()).collect();
        let placed = looks().flat_map(|l| &l.held).map(|f| (f, true));
        for ((f, i), place) in placed.chain(looks().flat_map(|l| &l.rest).map(|f| (f, false))) {
            let c = &files.closed[*i];
            // (What SQLite keeps beside a database it takes away by itself.)
            let beside = || c.leaves_written(&f.key) && database_of(f.short().0).is_some();
            if manner.free && files.is_theirs(f, c) && !c.names(f) || manner.own && c.how == How::Write && f.is_made() || !had.insert(&f.key) {
                continue;
            }
            if !place {
                if !beside() {
                    files.kept.push(noted(f, *i));
                }
            } else if (manner.free || manner.git) && fits(f, if c.how == How::Outside { MOST_OF_ONE } else { MOST_OF_NAMED }) {
                to_keep.push((f, *i, false));
            } else if manner.free {
                to_keep.push((f, *i, true));
            } else if !beside() {
                to_hold.push((f, *i));
            }
        }
        if let Some(g) = gone.filter(|g| !found.more.contains(g)) {
            let mut its: Vec<&Seen> = looks().flat_map(|l| l.files.values()).filter(|f| f.is_of_worth() && !(files.closed[g].data && is_left_behind(&f.path))).collect();
            if its.len() >= SMALL / 4 {
                its.sort_by_key(|f| f.rank());
                left[g] += its.len().saturating_sub(MOST);
                its.truncate(MOST);
            }
            for f in its {
                let small = fits(f, MOST_OF_ONE);
                to_keep.push((f, g, !small));
            }
        }
        // (In the folder for temporary files and in ".git" nobody watches.)
        let near: Vec<PathBuf> = if to_keep.iter().any(|k| k.2) { std::iter::once(std::env::temp_dir()).chain(git_root(project).map(|r| own_dir(&r))).collect() } else { Vec::new() };
        let until = Instant::now() + LONGEST_OPENING * if to_hold.len() + to_keep.len() < SMALL / 4 { 3 } else { 1 };
        let late: HashSet<usize> = found.more.iter().chain(&found.partly).chain(others.iter().flat_map(|l| &l.more)).copied().collect();
        let held = side_by_side(&to_hold, 16, until, |(f, i)| files.held.add(&files.held.slots, &f.path, files.closed[*i].how_for(&f.key) == How::Delete, &said[*i]));
        for ((f, i), done) in to_hold.iter().zip(held) {
            match done {
                Some(true) => files.names.push((f.inner().unwrap_or(&f.key).to_string(), f.name(), *i)),
                Some(false) => {}
                None => {
                    left[*i] += 1;
                    // (What an older look says of it may be the owner's last version.)
                    files.kept.extend(Some(noted(f, *i)).filter(|_| !old));
                }
            }
        }
        let kept = side_by_side(&to_keep, 16, until, |(f, i, large)| keep(f, *i, *large, old, manner.free, &near));
        for ((f, i, _), done) in to_keep.iter().zip(kept) {
            match done {
                Some(k) => {
                    if k.as_ref().is_some_and(|k| k.in_the_way) {
                        files.names.push((f.inner().unwrap_or(&f.key).to_string(), f.name(), *i));
                    }
                    files.kept.extend(k);
                }
                None => left[*i] += 1,
            }
        }
        files.more = (0..files.closed.len()).filter(|i| late.contains(i) || left[*i] > 0).map(|i| (files.closed[i].says(), Some(left[i]).filter(|_| !late.contains(&i)))).collect();
        {
            let mut many = lock(&TOO_MANY);
            for (i, c) in files.closed.iter().enumerate() {
                if late.contains(&i) || left[i] > 0 { many.insert(c.said.clone()) } else { many.remove(&c.said) };
            }
        }
        if fresh {
            let repos: BTreeMap<String, &PathBuf> = found.repos.iter().chain(others.iter().flat_map(|l| &l.repos)).map(|r| (key(r), r)).collect();
            files.stands = repos.iter().map(|(k, r)| (k.clone(), Stand::of(r))).collect();
            // Also those below the chat's folder, its submodules and worktrees.
            let asked: Vec<(&String, &PathBuf)> = repos.iter().filter(|(k, _)| manner.git && files.kept.iter().any(|f| lies_in(&f.file.key, k))).map(|(k, r)| (k, *r)).collect();
            let unsaved = side_by_side(&asked, 1, Instant::now() + LONGEST_ASKING, |(k, r)| {
                // Half-way through a merge what Git brought is in no commit either.
                let laid = files.stands.get(*k).filter(|s| s.halfway).and_then(|s| s.laid.as_deref());
                other_than(r, laid.unwrap_or("HEAD"))
            });
            files.unsaved = unsaved.into_iter().flatten().flatten().collect();
        }
        if fresh || !files.kept.is_empty() {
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

    /// Whether what a tool did to this file by itself is its own business: its
    /// output, reports, lists of packages, what it makes anew. A workbook that
    /// `Expand-Archive` wrote over or that lay in the folder a bundler emptied is
    /// not. `gone`: it took the file away; `came`: see [`Seen::is_old_output`].
    fn is_left_to_tools(&self, f: &Seen, c: &Closed, gone: bool, came: &mut HashMap<PathBuf, Vec<String>>) -> bool {
        // Nor is a file the rule calls by its name (`uv version --bump` and
        // "Không sửa file pyproject.toml."), or one in a folder it does
        // (`turbo run format` and "Không sửa thư mục test.").
        let named = c.names_folder_of(f);
        if c.names(f) || c.how == How::Write && named && !self.is_theirs(f, c) {
            return false;
        }
        // (Git itself takes files out of the folder there, and keeps them.)
        if self.is_theirs(f, c) || self.command.contains("sparse-checkout") {
            return true;
        }
        let own = f.is_of_a_tool() || f.is_remade();
        if gone {
            return !named && own || f.is_old_output(self.began, came);
        }
        // `Chỉ sửa: src/**` says where the agent works; a formatter, a generator
        // and a changelog go beyond it. (To update snapshots is an edit of them.)
        c.how == How::Outside || own && f.short().1 != "snap"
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
        // (Beside this command others ran that nothing kept from these files.)
        let lent = self.lent.take();
        let code = code || lent.is_some();
        // (The copies on the disk go when this is through.)
        let mut journal = self.journal.take();
        let kept = journal.as_mut().map_or_else(|| std::mem::take(&mut self.kept), Journal::stop);
        let Some(before) = self.before.take() else { return Vec::new() };
        let mut kept: Vec<Kept> = kept.into_iter().filter(|k| k.became(self.closed[k.by].how_for(&k.file.key)) != Became::Same).collect();
        // (Before anything is undone, for that touches folders as well.)
        kept.iter_mut().for_each(|k| k.last = self.last_touch(&k.file.path));
        // Tools alone may do what they do for their work, but for a kind of file
        // that is not to be made at all (`Cấm tạo: *.exe` and `rustc x.rs`), and
        // for the owner's own (see [`Files::is_left_to_tools`]). Most touch
        // nothing of all that: then nobody looks at the whole folder again.
        let tools = self.manner.free && !code;
        let kinds = self.manner.builds && self.closed.iter().any(Closed::is_kind);
        if tools && kept.is_empty() && !kinds {
            return Vec::new();
        }
        // (Cut short it would tell nothing.)
        let home = Home::new(&self.project.to_string_lossy());
        let now = if self.compares && before.complete && (!tools || kinds) { look_in(&self.closed, &home, &self.project, &self.workspace, self.manner, LONGEST * 3, true) } else { Look::default() };
        let beside = lent.iter().flat_map(|l| &l.0).map(|(h, _)| h.did_so_far()).collect();
        let m = Meanwhile { new: new_files(&before, &now), tools, beside, aside: LazyCell::new(aside_folder) };
        let mut git = Git::new(&self.stands, self.began, self.manner, &self.unsaved);
        let mut out = Vec::new();
        self.put_aside(&before, &home, &mut git, &m, &mut out);
        self.give_back(kept, &mut git, &m, &mut out);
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
        let counted = made.is_some() && copies_are_counted();
        let total = counted && f.size > diary.total().bytes;
        let Some(last) = touched(&f.path) else { return total };
        let (from, to) = (made.unwrap_or(last), made.map_or(last, |m| m.max(last)));
        let did = diary.during(from, to);
        diary.knows(to) && (did.acts == 0 || total || counted && !tools && (f.size > did.bytes || did.writes == 0 && f.size > 0))
    }

    /// When something was last done to a file, or to the folder it is missing
    /// from. `None`: the time that stands there says nothing. A copy may bear that
    /// of its original, and a server has a clock of its own.
    fn last_touch(&self, path: &Path) -> Option<SystemTime> {
        let at = if path.exists() { path } else { missing_from(path)?.0 };
        touched(at).filter(|t| *t >= self.began && !is_remote(path))
    }

    /// Who changed a file that was there before. Somebody else only when the
    /// command did nothing at all from the time it was written until it was last
    /// touched, or had written less by then than the change takes at least. `is`:
    /// what it holds now; `git`: Git changed it as well.
    fn who_changed(&self, k: &Kept, is: Option<&[u8]>, git: bool, m: &Meanwhile) -> Whose {
        let Ok(now) = fs::metadata(&k.file.path) else { return Whose::Its };
        let size = now.len();
        let (least, whole) = match (&k.how, is) {
            // (Nobody knows from what the last one started then.)
            _ if git => (1, 1),
            (Way::Text(was), Some(is)) => takes(was, is),
            // Another file stands in its place.
            (Way::Open(_), _) if !k.is_written_over() => (size, size),
            _ => (1, size),
        };
        // A database is written in pieces.
        let ending = k.file.short().1;
        let whole = if is_database(ending) || matches!(ending, "mdb" | "accdb" | "dbf") { least } else { whole };
        let written = written(&now, self.began, k.last);
        self.of_all(m, |diary| verdict(diary, self.began, k.last, written, (least, whole), m.tools))
    }

    /// Who deleted a file or took it away. All there is to tell by is when
    /// something last came into the folder it is missing from or went out of it,
    /// and that may have been another file.
    fn who_took(&self, k: &Kept, m: &Meanwhile) -> Whose {
        let whose = self.of_all(m, |diary| match k.last.filter(|t| diary.knows(*t)) {
            Some(last) if diary.during(self.began, last).acts == 0 => Whose::Others,
            Some(last) if diary.during(last, last).acts == 0 => Whose::Either,
            _ => Whose::Its,
        });
        // (Programs delete for good; a person puts it into the recycle bin.)
        let in_bin = || k.id.and_then(|id| place_of(&k.file.path, id)).is_some_and(|p| p.contains("$recycle.bin"));
        if whose == Whose::Its && in_bin() { Whose::Either } else { whose }
    }

    /// The verdict over the command and those that were let at the files beside
    /// it. Whose doings nobody noted, it was; and nobody is let off when a program
    /// was at work that is not in the notes.
    fn of_all(&self, m: &Meanwhile, says: impl Fn(&Diary) -> Whose) -> Whose {
        let all = || std::iter::once(self.diary.as_ref()).chain(m.beside.iter().map(Option::as_ref));
        let whose = all().map(|d| d.map_or(Whose::Its, &says)).max().unwrap_or(Whose::Its);
        if super::process::works_elsewhere(&self.command) || all().flatten().any(|d| d.elsewhere) { whose.max(Whose::Either) } else { whose }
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

    fn put_aside(&self, before: &Look, home: &Home, git: &mut Git, m: &Meanwhile, out: &mut Vec<Undone>) {
        let targets: Vec<Vec<Target>> = self.closed.iter().map(|c| c.targets(home)).collect();
        // (File systems keep their own time, a tick behind.)
        let began = self.began - Duration::from_millis(50);
        let mut gone = None;
        let mut back: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        // By what closes them: the names of what was moved, and of what could not be.
        let mut by: BTreeMap<usize, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for f in &m.new {
            // Where no new file may be at all, another name makes none, and what
            // the project's own script writes is no work of the agent's.
            let spared = |c: &Closed| (c.is_all() || c.how == How::Outside) && (self.manner.own || fs::metadata(&f.path).and_then(|m| m.created()).is_ok_and(|t| t < began));
            let Some((i, c)) = self.closed.iter().enumerate().find(|(i, c)| (!m.tools || c.is_kind()) && c.closes_new(&targets[*i], f) && !self.is_waived(c) && !spared(c)) else { continue };
            if c.how == How::Write && self.is_copy(before, &targets[i][0], f) {
                continue;
            }
            match self.came(before, f, m.tools, &mut gone) {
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
            let moved = move_to(&f.path, &m.aside.join(inside(f))).is_some();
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
                its: true,
            });
        }
        for (i, (moved, stuck)) in by {
            let c = &self.closed[i];
            if !moved.is_empty() {
                let (names, place) = (listed(&moved), shown(&m.aside));
                out.push(Undone {
                    violation: c.violation(format!("the command made {names}, where this rule allows no new file; it was moved to {place}"), "leave it there and tell the user, or write it to a place the rules allow"),
                    notice: say!("A command made files where the rule “{}” allows none; PUNI moved them to {place}: {names}", "Một lệnh đã tạo tệp ở chỗ quy tắc “{}” không cho; PUNI đã chuyển sang {place}: {names}", c.says()),
                    its: true,
                });
            }
            if !stuck.is_empty() {
                let names = listed(&stuck);
                out.push(Undone {
                    violation: c.violation(format!("the command made {names}, where this rule allows no new file; a program has it open, so it could not be moved away"), "tell the user"),
                    notice: say!("A command made files where the rule “{}” allows none; a program has them open, so they are still there: {names}", "Một lệnh đã tạo tệp ở chỗ quy tắc “{}” không cho; tệp đang mở trong một chương trình nên vẫn còn đó: {names}", c.says()),
                    its: true,
                });
            }
        }
    }

    fn give_back(&self, kept: Vec<Kept>, git: &mut Git, m: &Meanwhile, out: &mut Vec<Undone>) {
        // By what closes them, and whether it may have been the owner: gone and
        // put back, changed and put back, lost, back without what Git had brought.
        let mut by: BTreeMap<(usize, bool), [Vec<String>; 4]> = BTreeMap::new();
        let (mut stash, mut came) = (false, HashMap::new());
        // What belongs to one state of a database comes back only with that:
        // beside a newer one SQLite would play the old state back.
        let away: HashSet<String> = kept.iter().filter(|k| !k.file.path.exists()).map(|k| k.file.key.clone()).collect();
        for k in kept.into_iter().filter(|k| database_of(&k.file.key).is_none_or(|d| away.contains(d))) {
            let (f, c) = (&k.file, &self.closed[k.by]);
            // (Another rule may have brought it back a moment ago.)
            let gone = match k.became(c.how_for(&f.key)) {
                Became::Same => continue,
                b => b == Became::Gone,
            };
            if lock(&self.held.by_right).contains(&f.key) || self.is_waived(c) {
                continue;
            }
            if m.tools && self.is_left_to_tools(f, c, gone, &mut came) || !gone && !k.in_the_way && is_open(&f.path) {
                continue;
            }
            let was = if let Way::Text(t) = &k.how { Some(t.clone()) } else { None };
            let was = was.as_ref().map(|t| t.as_slice());
            let is = was.filter(|_| !gone).and_then(|_| fs::read(&f.path).ok());
            let same = || if is.is_some() { is.as_deref() == was } else { !k.is_written_over() && k.is_in(&f.path) };
            // Not where the rule calls the file or its folder by name; but Git LFS
            // only puts the file in the place of its note.
            let named = || c.names(f) || c.names_folder_of(f);
            let anew = || was.zip(is.as_deref()).is_some_and(|(was, is)| was.starts_with(b"version https://git-lfs.github.com/") || !named() && is_written_anew(was, is, f.short().0, f.short().1));
            if !gone && (same() || m.tools && anew()) {
                continue;
            }
            // Another name is no deletion, where only deleting is forbidden.
            let moved = || k.lives() || m.new.iter().any(|n| n.size == f.size && k.is_in(&n.path));
            if gone && (c.how == How::Gone && (moved() || git.stashed(f)) || git.has_it_elsewhere(f)) {
                continue;
            }
            // As Git left it: that is Git's doing. What the owner had not
            // committed yet is still in it, or comes back when the merge is over.
            let (did, mine) = (git.did(f), self.unsaved.contains(&f.key) && !git.put_off(f));
            if did && if mine { !gone && git.is_changed(f) && git.is_merged(f, was, is.as_deref()) } else { git.left_it_so(f) } {
                continue;
            }
            let whose = if gone { self.who_took(&k, m) } else { self.who_changed(&k, is.as_deref(), did, m) };
            if whose == Whose::Others {
                continue;
            }
            // Git has what it brought itself; of all else the old state is here,
            // unless the file could only be looked at or was written into.
            let has = did && !mine;
            let whole = !matches!(k.how, Way::Not | Way::Noted) && (gone || !k.is_written_over());
            stash |= !has && git.stashed(f);
            // What stands there now may be somebody's work: it is kept.
            let safe = (has || whole) && (gone || copy_to(&f.path, &m.aside.join(inside(f))).is_some());
            let by_git = safe && has && git.put_right(f);
            // (Git may refuse; the text that was there before is better than none.)
            let done = by_git || safe && whole && k.how.write(&f.path);
            if let (true, Some(t), Ok(file)) = (done && !by_git, f.time, fs::OpenOptions::new().write(true).open(&f.path)) {
                let _ = file.set_modified(t);
            }
            let what = if !done { 2 } else if has && !by_git { 3 } else { usize::from(!gone) };
            by.entry((k.by, whose == Whose::Either)).or_default()[what].push(f.name());
        }
        let rest = if stash { "; Git's stash holds a copy of it, so `git stash pop` will refuse: take only the other files out (git checkout stash@{0} -- <file>)" } else { "" };
        for ((i, maybe), mut names) in by {
            let c = &self.closed[i];
            names.iter_mut().for_each(|n| n.sort());
            let [gone, changed, lost, older] = names.map(|n| (!n.is_empty()).then(|| listed(&n)));
            // (Then nothing says for sure that a rule was broken.)
            let doubt = || format!("while this ran, which the owner's rule \"{}\" forbids; it may have been this command or the user", c.says());
            let mut tell = |problem: String, fix: &str, notice: String| out.push(Undone { violation: c.violation(problem, fix), notice, its: !maybe });
            match gone {
                Some(names) if maybe => tell(
                    format!("{names} was deleted {}, so it was put back", doubt()),
                    "Leave it there. If the user deleted it, they can do so once more",
                    say!("While a command ran, files under the rule “{}” were deleted, by the command or by you. PUNI put them back, as the rule wants it; if it was you, delete them once more: {names}", "Trong lúc chạy lệnh có tệp thuộc quy tắc “{}” bị xoá, không rõ là do lệnh hay do bạn. PUNI đã trả lại theo đúng quy tắc; nếu chính bạn xoá thì bạn cứ xoá lại: {names}", c.says()),
                ),
                Some(names) => tell(
                    format!("the command removed {names}; it was put back"),
                    &format!("leave the files where they are; tell the user which ones you would delete{rest}"),
                    say!("A command removed files against the rule “{}”; PUNI put them back: {names}", "Một lệnh đã xoá tệp, trái quy tắc “{}”; PUNI đã trả lại: {names}", c.says()),
                ),
                None => {}
            }
            match changed.map(|names| (names, shown(&m.aside))) {
                Some((names, place)) if maybe => tell(
                    format!("{names} was changed {}, so it was put back as it was, and the changed version lies in {place}", doubt()),
                    "Leave it as it is, and tell the user where that version lies",
                    say!("While a command ran, files under the rule “{}” were changed, by the command or by you. PUNI put them back as they were, as the rule wants it; if it was you, your version is in {place}: {names}", "Trong lúc chạy lệnh có tệp thuộc quy tắc “{}” bị sửa, không rõ là do lệnh hay do bạn. PUNI đã trả lại như cũ theo đúng quy tắc; nếu chính bạn sửa thì bản của bạn nằm ở {place}: {names}", c.says()),
                ),
                Some((names, place)) => tell(
                    format!("the command changed {names}; it was put back as it was (what was changed is in {place})"),
                    &format!("leave it as it is; tell the user what you would change{rest}"),
                    say!("A command changed files against the rule “{}”; PUNI put them back as they were, the changed ones are in {place}: {names}", "Một lệnh đã sửa tệp, trái quy tắc “{}”; PUNI đã trả lại như cũ, bản bị sửa nằm ở {place}: {names}", c.says()),
                ),
                None => {}
            }
            match lost {
                Some(names) if maybe => tell(
                    format!("{names} was changed or deleted {}, and it could not be put back", doubt()),
                    "Tell the user at once",
                    say!("While a command ran, files under the rule “{}” were changed or deleted, by the command or by you, and PUNI could not put them back: {names}", "Trong lúc chạy lệnh có tệp thuộc quy tắc “{}” bị sửa hoặc xoá, không rõ là do lệnh hay do bạn, và PUNI không trả lại được: {names}", c.says()),
                ),
                Some(names) => tell(
                    format!("the command removed or changed {names}; it could not be put back"),
                    "tell the user at once",
                    say!("A command removed or changed files against the rule “{}”, and PUNI could not put them back: {names}", "Một lệnh đã xoá hoặc sửa tệp, trái quy tắc “{}”, và PUNI không trả lại được: {names}", c.says()),
                ),
                None => {}
            }
            if let Some(names) = older {
                tell(
                    format!("Git brought a new state of {names}, and then this file was changed or deleted; Git could not give that state back, so it holds again what it held before the command, without what Git brought"),
                    "look at it with `git diff HEAD` before anything is committed, and tell the user",
                    say!("Git brought a new state of files under the rule “{}”, and then they were changed or deleted. Git could not give that state back, so PUNI put back the text from before the command, without what Git had brought: look at them before you commit. {names}", "Git vừa đưa về bản mới của tệp thuộc quy tắc “{}” thì các tệp đó lại bị sửa hoặc xoá. Không lấy lại được bản mới từ Git, nên PUNI đã trả lại bản có trước khi chạy lệnh, chưa có phần Git vừa đưa về: hãy xem lại trước khi commit. {names}", c.says()),
                );
            }
        }
    }

    /// Why a command could not write or delete a file: without it the model
    /// looks for another cause. When it says which file, and failed, that is a
    /// rule somebody tried to break.
    pub(super) fn explain(&self, output: &str, failed: bool) -> Option<(String, Option<Violation>)> {
        const BUSY: &[&str] = &["device or resource busy", "being used by another process", "permission denied", "ebusy", "eperm"];
        const REFUSED: &[&str] = &["eacces", "access is denied", "access to the path", "cannot access the file", "invalid argument", "operation not permitted", "unable to unlink"];
        // SQLite does not say which one.
        const DATABASE: &[&str] = &["readonly database", "read-only database", "unable to open database file"];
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
            // (Not one that is only kept from being deleted.)
            let of_one = |inner: &str, i: usize| inner.rsplit_once('.').is_some_and(|(_, e)| is_database(e)) && self.closed[i].how_for(inner) != How::Delete;
            let (_, name, i) = self.names.iter().find(|(inner, _, i)| of_one(inner, *i)).filter(|_| failed && DATABASE.iter().any(|r| low.contains(r)))?;
            return Some((format!("({name} is kept closed by the owner's rule \"{}\" while a command runs: a program that writes into this database is told that it is read-only or cannot be opened. If it is about that one, do not look for another cause or for a way around it.)", self.closed[*i].says()), None));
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
        let Some((inner, name, i)) = named else {
            // It names none of them: that may still be why.
            let c = &self.closed[self.names.first().filter(|_| failed && busy && !low.contains("publickey"))?.2];
            return Some((format!("(While a command runs, files are kept closed by the owner's rule \"{}\". If one of them could not be written, moved or deleted, that is the cause: do not look for another one or for a way around it.{build})", c.says()), None));
        };
        let c = &self.closed[*i];
        let how = match c.how_for(inner) {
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

// ----------------------------------------- what PUNI's end must not take along

/// How much the copies of one command may take on the disk. What does not fit is
/// told, like all that cannot be saved.
const MOST_SAVED: u64 = 500_000_000;
/// How often everything is looked at when Windows cannot tell what was touched.
const LOOK_AGAIN: Duration = Duration::from_secs(3);

/// The folder for them, with one of its own for each command.
fn saved_folder() -> PathBuf {
    crate::config::data_dir().join("put-back")
}

/// This run of PUNI: what another one has left there is gone through at the start.
static RUN: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().simple().to_string());

fn nanos(t: Option<SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64)
}

/// The size of a file and when it was changed, as they are written down.
fn stamp(m: &fs::Metadata) -> (u64, u64) {
    (m.len(), nanos(m.modified().ok()))
}

/// Something to wait for besides the disk. Once set it stays so.
#[cfg(windows)]
struct Event(windows_sys::Win32::Foundation::HANDLE);

// (Any thread may use a handle.)
#[cfg(windows)]
unsafe impl Send for Event {}
#[cfg(windows)]
unsafe impl Sync for Event {}

#[cfg(windows)]
impl Event {
    fn new() -> Option<Self> {
        let h = unsafe { windows_sys::Win32::System::Threading::CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        (!h.is_null()).then_some(Self(h))
    }

    fn set(&self) {
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.0) };
    }
}

#[cfg(windows)]
impl Drop for Event {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(not(windows))]
struct Event;

#[cfg(not(windows))]
impl Event {
    fn new() -> Option<Self> {
        None
    }

    fn set(&self) {}
}

/// What a file held, to be written down.
enum Was {
    Text(Arc<Vec<u8>>),
    File(File),
}

/// The file the copies of one command go into, one behind the other: so a disk
/// that is slow has to be waited for once, not for each of a thousand files. It
/// is made with the first copy.
struct Out {
    dir: PathBuf,
    file: Option<File>,
    bytes: u64,
    /// Which are in it, by their number, and how the file was then: gone, or its
    /// size and time.
    had: HashMap<usize, Option<(u64, u64)>>,
    /// Something was written that may not be on the disk yet.
    fresh: bool,
}

impl Out {
    /// Writes one more down: a line that says what it is, what it held, and a sum
    /// over that, for the power may go at any moment.
    fn put(&mut self, mut head: Value, was: Option<Was>, over: &AtomicBool) -> std::io::Result<()> {
        use std::io::{Error, Read, Seek, SeekFrom, Write};
        if self.file.is_none() {
            fs::create_dir_all(&self.dir)?;
            self.file = Some(File::create(self.dir.join("copies"))?);
        }
        self.fresh = true;
        let Some(file) = self.file.as_mut() else { return Ok(()) };
        let size = match &was {
            Some(Was::Text(t)) => t.len() as u64,
            Some(Was::File(f)) => f.metadata()?.len(),
            None => 0,
        };
        let Some(was) = was.filter(|_| self.bytes + size <= MOST_SAVED) else {
            return file.write_all(format!("{head}\n").as_bytes());
        };
        let begin = file.stream_position()?;
        let copy = || -> std::io::Result<()> {
            head["bytes"] = size.into();
            file.write_all(format!("{head}\n").as_bytes())?;
            let mut sum = ring::digest::Context::new(&ring::digest::SHA256);
            match was {
                Was::Text(t) => {
                    file.write_all(&t)?;
                    sum.update(&t);
                }
                Was::File(mut f) => {
                    let (mut piece, mut left) = (vec![0u8; 1 << 20], size);
                    while left > 0 {
                        // (The command is over: what it did is undone right now.)
                        if over.load(Ordering::SeqCst) {
                            return Err(Error::other("over"));
                        }
                        let n = (f.read(&mut piece)? as u64).min(left);
                        if n == 0 {
                            return Err(Error::other("shorter than it was"));
                        }
                        file.write_all(&piece[..n as usize])?;
                        sum.update(&piece[..n as usize]);
                        left -= n;
                    }
                }
            }
            file.write_all(format!("\n{}\n", hex(sum)).as_bytes())
        };
        let done = copy();
        if done.is_err() {
            // The disk is full: what stands there already must stay readable.
            file.set_len(begin)?;
            file.seek(SeekFrom::Start(begin))?;
            head["bytes"] = Value::Null;
            return file.write_all(format!("{head}\n").as_bytes());
        }
        self.bytes += size;
        done
    }
}

fn hex(sum: ring::digest::Context) -> String {
    sum.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Copies of what a command deletes or changes against a rule while it runs. To
/// put it back afterwards PUNI's memory will do, but that goes with PUNI: when it
/// is closed, breaks down or the power goes. So as soon as Windows tells that
/// such a file is gone or another one, what it held goes to the disk. As long as
/// a command touches none of them nothing is written.
struct Copies {
    kept: Mutex<Vec<Kept>>,
    /// Which of them bear a name, and the folders they lie in.
    names: HashMap<String, Vec<usize>>,
    folders: HashSet<String>,
    /// What closes them, and what is known of the command.
    files: Files,
    held: Weak<Held>,
    over: AtomicBool,
    stop: Event,
    out: Mutex<Out>,
}

impl Copies {
    /// Looks what became of these, and saves what they held.
    fn look(&self, which: impl Iterator<Item = usize>) {
        for i in which {
            if self.over.load(Ordering::SeqCst) {
                return;
            }
            self.save(i);
        }
        let mut out = lock(&self.out);
        if std::mem::take(&mut out.fresh) {
            let _ = out.file.as_ref().map(File::sync_data);
        }
    }

    fn save(&self, i: usize) {
        // (Whoever ends this waits for the first lock.)
        let mut out = lock(&self.out);
        let kept = lock(&self.kept);
        let Some(k) = kept.get(i).filter(|_| !self.over.load(Ordering::SeqCst)) else { return };
        let (f, c) = (&k.file, &self.files.closed[k.by]);
        let became = k.became(c.how_for(&f.key));
        let gone = became == Became::Gone;
        let seen = if gone { None } else { fs::metadata(&f.path).ok().as_ref().map(stamp) };
        let allowed = || self.held.upgrade().is_some_and(|h| lock(&h.by_right).contains(&f.key) || lock(&h.waived).contains(c));
        if became == Became::Same || out.had.get(&i) == Some(&seen) || allowed() || gone && k.lives() {
            return;
        }
        let Some(path) = f.path.to_str() else { return };
        // What Git or a tool does for its own work is not put in its place again
        // without anybody who knows what they did.
        let manner = self.files.manner;
        let place = !manner.git && !(manner.free && self.files.is_left_to_tools(f, c, gone, &mut HashMap::new()));
        // (It may also be the owner's Git, or another command's: `git switch` beside a
        // server. That shows once it is through, so at the start it is looked at.)
        let stood = Git::root(f).and_then(|r| Some((r.to_str()?.to_string(), self.files.stands.get(&key(&r))?.mark())));
        let again = out.had.insert(i, seen).is_some();
        let was = match &k.how {
            _ if again => None,
            Way::Text(t) => Some(Was::Text(t.clone())),
            Way::Open(held) if gone || !k.is_written_over() => content_of(held).map(Was::File),
            _ => None,
        };
        let head = json!({ "path": path, "name": f.name(), "said": c.says(), "size": f.size, "time": nanos(f.time), "id": k.id, "gone": !matches!(c.how_for(&f.key), How::Write | How::Outside), "place": place, "stood": stood, "seen": seen, "again": again });
        drop(kept);
        let _ = out.put(head, was, &self.over);
    }

    /// Waits for what Windows tells of a folder and all below it, until the command
    /// is over. `ready` goes as soon as nothing can be missed any more.
    #[cfg(windows)]
    fn watch(&self, root: &Path, ready: std::sync::mpsc::Sender<()>) {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows_sys::Win32::Storage::FileSystem::{
            ReadDirectoryChangesW, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        };
        use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject, INFINITE};
        use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
        // (Open like that it is in nobody's way, and no folder below it is open.)
        const WHAT: u32 = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        let dir = fs::OpenOptions::new().access_mode(FILE_LIST_DIRECTORY).share_mode(7).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED).open(root);
        let (Ok(dir), Some(news)) = (dir, Event::new()) else { return };
        let (base, handle) = (key(root), dir.as_raw_handle() as HANDLE);
        // (Windows wants it to begin where a number of four bytes may.)
        let mut told = vec![0u32; 16 * 1024];
        let (mut ready, mut moved, mut looked) = (Some(ready), false, None::<Instant>);
        loop {
            let mut wait = OVERLAPPED { hEvent: news.0, ..Default::default() };
            let asked = unsafe { ReadDirectoryChangesW(handle, told.as_mut_ptr().cast(), (told.len() * 4) as u32, 1, WHAT, std::ptr::null_mut(), &mut wait, None) } != 0;
            drop(ready.take());
            if !asked {
                return;
            }
            let mut n = 0u32;
            if unsafe { WaitForMultipleObjects(2, [news.0, self.stop.0].as_ptr(), 0, INFINITE) } != WAIT_OBJECT_0 {
                // (It must not write into `told` once that is gone.)
                unsafe {
                    CancelIoEx(handle, &wait);
                    GetOverlappedResult(handle, &wait, &mut n, 1);
                }
                return;
            }
            // (The folder itself is gone.)
            if unsafe { GetOverlappedResult(handle, &wait, &mut n, 0) } == 0 {
                return;
            }
            // Nothing: it was too much to be told.
            let (mut all, mut gone, mut names) = (n == 0, false, HashSet::new());
            for (what, name) in changes(&told[..(n as usize).div_ceil(4).min(told.len())]) {
                let k = format!("{base}/{name}");
                gone |= what == FILE_ACTION_REMOVED;
                if self.names.contains_key(&k) {
                    names.insert(k);
                } else if self.folders.contains(&k) {
                    // From now on what lies in it goes by another name.
                    moved |= matches!(what, FILE_ACTION_RENAMED_OLD_NAME | FILE_ACTION_REMOVED);
                } else {
                    all |= moved && what == FILE_ACTION_REMOVED;
                }
            }
            if all {
                let rest = looked.map_or(Duration::ZERO, |t| LOOK_AGAIN.saturating_sub(t.elapsed()));
                if unsafe { WaitForSingleObject(self.stop.0, rest.as_millis() as u32) } == WAIT_OBJECT_0 {
                    return;
                }
                self.look(self.names.values().flatten().copied());
                looked = Some(Instant::now());
            } else if !names.is_empty() {
                let its = || names.iter().filter_map(|k| self.names.get(k)).flatten().copied();
                self.look(its());
                // (Windows may tell of it a moment before the name is gone.)
                if gone {
                    std::thread::sleep(Duration::from_millis(20));
                    self.look(its());
                }
            }
        }
    }

    #[cfg(not(windows))]
    fn watch(&self, _root: &Path, _ready: std::sync::mpsc::Sender<()>) {}

    fn end(&self) {
        self.over.store(true, Ordering::SeqCst);
        self.stop.set();
    }
}

/// What Windows tells of a folder (FILE_NOTIFY_INFORMATION): what was done, and to
/// what, in small letters.
fn changes(words: &[u32]) -> Vec<(u32, String)> {
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some(&[next, what, bytes]) = words.get(at..at + 3) {
        let name: Vec<u16> = (0..bytes as usize / 2).filter_map(|i| words.get(at + 3 + i / 2).map(|w| (w >> (16 * (i % 2))) as u16)).collect();
        out.push((what, String::from_utf16_lossy(&name).replace('\\', "/").to_lowercase()));
        if next == 0 {
            break;
        }
        at += next as usize / 4;
    }
    out
}

/// The command's hold on its [`Copies`]. They go once its files have been put
/// right; when it goes without that they stay for the next start.
struct Journal {
    copies: Arc<Copies>,
    done: bool,
}

impl Journal {
    /// The command is over. What was remembered comes back, and nobody else has any
    /// of it open.
    fn stop(&mut self) -> Vec<Kept> {
        self.done = true;
        self.copies.end();
        let _out = lock(&self.copies.out);
        std::mem::take(&mut *lock(&self.copies.kept))
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.copies.end();
        let mut out = lock(&self.copies.out);
        if self.done && out.file.take().is_some() {
            let _ = fs::remove_dir_all(&out.dir);
        }
    }
}

impl Files {
    /// From now on what could only be put back from memory outlives PUNI's end, see
    /// [`Copies`].
    pub(super) fn save_copies(&mut self) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // (Of what lies on a server nobody can tell.)
        let own = self.closed.iter().flat_map(|c| &c.patterns).filter_map(Pattern::root).filter(|r| !is_remote(r)).map(|r| super::real_path(&r));
        let mut roots: Vec<(PathBuf, String)> = Vec::new();
        for r in std::iter::once(self.project.clone()).chain(self.elsewhere.iter().cloned()).chain(own) {
            let r = if r.is_file() { r.parent().map(Path::to_path_buf).unwrap_or(r) } else { r };
            let k = key(&r);
            let known = roots.iter().any(|(_, o)| k == *o || lies_in(&k, o));
            if roots.len() < 4 && !known && !is_remote(&r) && r.components().count() > 2 && r.is_dir() && self.kept.iter().any(|f| lies_in(&f.file.key, &k)) {
                roots.push((r, k));
            }
        }
        let Some(stop) = (if roots.is_empty() { None } else { Event::new() }) else { return };
        let mut stands = self.stands.clone();
        for r in self.before.iter().flat_map(|l| &l.repos) {
            stands.entry(key(r)).or_insert_with(|| Stand::of(r));
        }
        let kept = std::mem::take(&mut self.kept);
        let (mut names, mut folders): (HashMap<String, Vec<usize>>, HashSet<String>) = Default::default();
        for (i, k) in kept.iter().enumerate() {
            names.entry(k.file.key.clone()).or_default().push(i);
            for (at, _) in k.file.key.match_indices('/').rev() {
                if !folders.insert(k.file.key[..at].to_string()) {
                    break;
                }
            }
        }
        // (As much of the command as [`Copies::save`] asks for.)
        let files = Self { closed: self.closed.clone(), project: self.project.clone(), elsewhere: Vec::new(), workspace: self.workspace.clone(), manner: self.manner, command: self.command.clone(), held: Arc::default(), names: Vec::new(), before: None, stands, compares: false, kept: Vec::new(), unsaved: HashSet::new(), began: self.began, diary: None, lent: None, more: Vec::new(), journal: None };
        let out = Out { dir: saved_folder().join(format!("{}-{}", *RUN, NEXT.fetch_add(1, Ordering::Relaxed))), file: None, bytes: 0, had: HashMap::new(), fresh: false };
        let copies = Arc::new(Copies { kept: Mutex::new(kept), names, folders, files, held: Arc::downgrade(&self.held), over: AtomicBool::new(false), stop, out: Mutex::new(out) });
        for (root, _) in roots {
            let (its, (ready, begun)) = (copies.clone(), std::sync::mpsc::channel());
            let at_it = std::thread::Builder::new().name("punibot-copies".into()).spawn(move || its.watch(&root, ready));
            if at_it.is_ok() {
                // (It tells by going away, which takes no time.)
                let _ = begun.recv_timeout(Duration::from_millis(300));
            }
        }
        self.journal = Some(Journal { copies, done: false });
    }
}

/// A file out of [`Copies`] of an earlier run.
struct Saved {
    path: PathBuf,
    name: String,
    said: String,
    was: (u64, u64),
    id: Option<u64>,
    /// Only that it is gone breaks the rule.
    gone: bool,
    /// It may be put in its place again.
    place: bool,
    /// ... as long as its repository stands as it did when the command began: that,
    /// and how it stood ([`Stand::mark`]).
    stood: Option<(PathBuf, String)>,
    /// How it was when it was looked at last; `None`: gone.
    seen: Option<(u64, u64)>,
    /// Where what it held stands, how long that is, and the sum over it. Nothing: it
    /// could not be saved.
    copy: Option<(u64, u64, String)>,
}

/// What stands in such a file, as far as it was written to its end.
fn read_saved(file: &mut std::io::BufReader<File>) -> Vec<Saved> {
    use std::io::{BufRead, Seek, SeekFrom};
    let mut out: Vec<Saved> = Vec::new();
    loop {
        let mut line = String::new();
        let Some(v) = file.read_line(&mut line).ok().filter(|n| *n > 0).and_then(|_| serde_json::from_str::<Value>(&line).ok()) else { return out };
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let number = |v: &Value| v.as_u64().unwrap_or_default();
        let (path, place) = (PathBuf::from(text("path")), v["place"] == true);
        let seen = v["seen"].as_array().map(|a| (a.first().map_or(0, number), a.get(1).map_or(0, number)));
        let stood = v["stood"].as_array().and_then(|a| Some((PathBuf::from(a.first()?.as_str()?), a.get(1)?.as_str()?.to_string())));
        if v["again"] == true {
            out.iter_mut().filter(|s| s.path == path).for_each(|s| (s.seen, s.place) = (seen, place));
            continue;
        }
        let copy = v["bytes"].as_u64().and_then(|n| {
            let at = file.stream_position().ok()?;
            file.seek(SeekFrom::Start(at.checked_add(n)?)).ok()?;
            let mut sum = String::new();
            file.read_line(&mut sum).ok()?;
            file.read_line(&mut sum).ok()?;
            Some((at, n, sum.trim().to_string()))
        });
        out.push(Saved { path, name: text("name"), said: text("said"), was: (number(&v["size"]), number(&v["time"])), id: v["id"].as_u64(), gone: v["gone"] == true, place, stood, seen, copy });
    }
}

/// Writes a copy to `to`, whole or not at all. `Some(false)`: there is no whole one.
/// `None`: it could not be written there.
fn unpack(file: &mut std::io::BufReader<File>, s: &Saved, to: &Path) -> Option<bool> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let Some((at, len, wanted)) = &s.copy else { return Some(false) };
    let beside = to.with_file_name(format!("{}.puni", to.file_name().unwrap_or_default().to_string_lossy()));
    let mut write = || -> std::io::Result<bool> {
        fs::create_dir_all(to.parent().unwrap_or(to))?;
        file.seek(SeekFrom::Start(*at))?;
        let mut out = File::create(&beside)?;
        let (mut sum, mut piece, mut left) = (ring::digest::Context::new(&ring::digest::SHA256), vec![0u8; 1 << 20], *len);
        while left > 0 {
            let n = (file.read(&mut piece)? as u64).min(left);
            if n == 0 {
                return Ok(false);
            }
            out.write_all(&piece[..n as usize])?;
            sum.update(&piece[..n as usize]);
            left -= n;
        }
        if hex(sum) != *wanted {
            return Ok(false);
        }
        out.set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(s.was.1))?;
        drop(out);
        fs::rename(&beside, to)?;
        Ok(true)
    };
    let done = write().ok();
    if done != Some(true) {
        let _ = fs::remove_file(&beside);
    }
    done
}

/// Puts back what one command had deleted or changed when PUNI ended, and says so
/// to the owner. Nothing he has done since is lost: where that is not certain both
/// versions stay. The second: some copies could be written nowhere (the disk is
/// full), so they must be there at the next start as well.
fn put_back_from(dir: &Path, aside: &LazyCell<PathBuf>) -> (Vec<String>, bool) {
    let file = match File::open(dir.join("copies")) {
        Ok(f) => f,
        Err(e) => return (Vec::new(), e.kind() != std::io::ErrorKind::NotFound),
    };
    let mut file = std::io::BufReader::new(file);
    // What an earlier start was through with, while others had to wait.
    let list = dir.join("done");
    let earlier = fs::read_to_string(&list).unwrap_or_default();
    let mut done: Vec<String> = earlier.lines().map(str::to_string).collect();
    let mut stands: HashMap<PathBuf, Option<String>> = HashMap::new();
    // By the owner's line: gone and put back, changed and put back, only laid aside,
    // lost, still here.
    let mut by: BTreeMap<String, [Vec<String>; 5]> = BTreeMap::new();
    for s in read_saved(&mut file) {
        let path = s.path.to_string_lossy().into_owned();
        if earlier.lines().any(|l| l == path) {
            continue;
        }
        let now = fs::symlink_metadata(&s.path).ok().as_ref().map(stamp);
        // It only has another name, or lies in the recycle bin.
        let moved = || s.id.is_some_and(|id| lives_on(&s.path, id));
        // (SQLite would play it into a newer database.)
        let outlived = || s.path.to_str().and_then(database_of).is_some_and(|d| Path::new(d).exists());
        if now == Some(s.was) || now.is_some() && s.gone || now.is_none() && (moved() || outlived()) {
            done.push(path);
            continue;
        }
        // Another branch has files of its own: one of the old branch in it would be in
        // Git's way. (Where no repository is left it was not Git.)
        let as_then = s.stood.as_ref().is_none_or(|(root, then)| {
            let is = stands.entry(root.clone()).or_insert_with(|| root.join(".git").exists().then(|| Stand::of(root).mark()));
            is.as_ref().is_none_or(|is| is == then)
        });
        // The owner may have worked on it since; and PUNI's own files hold the rules.
        let place = s.place && as_then && (now.is_none() || now == s.seen) && !crate::workspaces::path_is_within(&crate::config::data_dir(), &s.path);
        let there = || aside.join(s.name.replace(':', "").trim_start_matches('/'));
        let safe = place && s.copy.is_some() && (now.is_none() || copy_to(&s.path, &there()).is_some());
        let _open = let_go(&s.path);
        let back = if safe || s.copy.is_none() { unpack(&mut file, &s, &s.path) } else { None };
        let what = match back {
            Some(true) => usize::from(now.is_some()),
            Some(false) => 3,
            None => match free_place(&there()).and_then(|p| unpack(&mut file, &s, &p)) {
                Some(true) => 2,
                Some(false) => 3,
                None => 4,
            },
        };
        if what < 4 {
            done.push(path);
        }
        by.entry(s.said.clone()).or_default()[what].push(s.name);
    }
    let waits = by.values().any(|n| !n[4].is_empty());
    if waits {
        // (Else what is put back now would come once more, also when the owner has
        // deleted it since.)
        let _ = fs::write(&list, done.join("\n"));
    }
    let mut out = Vec::new();
    for (said, names) in by {
        let [gone, changed, laid, lost, here] = names.map(|mut n| {
            n.sort();
            (!n.is_empty()).then(|| listed(&n))
        });
        out.extend(gone.map(|names| say!("PUNI was closed while a command was still running, and by then files under the rule “{said}” had been deleted, by the command or by you. PUNI has put them back, as the rule wants it; if it was you, delete them once more: {names}", "PUNI bị tắt giữa lúc một lệnh còn chạy, và lúc đó có tệp thuộc quy tắc “{said}” đã bị xoá, không rõ là do lệnh hay do bạn. PUNI đã trả lại theo đúng quy tắc; nếu chính bạn xoá thì bạn cứ xoá lại: {names}")));
        let place = if changed.is_some() || laid.is_some() { shown(aside) } else { String::new() };
        out.extend(changed.map(|names| say!("PUNI was closed while a command was still running, and by then files under the rule “{said}” had been changed, by the command or by you. PUNI has put them back as they were; if it was you, your version is in {place}: {names}", "PUNI bị tắt giữa lúc một lệnh còn chạy, và lúc đó có tệp thuộc quy tắc “{said}” đã bị sửa, không rõ là do lệnh hay do bạn. PUNI đã trả lại như cũ; nếu chính bạn sửa thì bản của bạn nằm ở {place}: {names}")));
        out.extend(laid.map(|names| say!("PUNI was closed while a command was still running, and by then files under the rule “{said}” had been deleted or changed. It may have been Git, a build or you, so PUNI left them as they are now; what they held before is in {place}: {names}", "PUNI bị tắt giữa lúc một lệnh còn chạy, và lúc đó có tệp thuộc quy tắc “{said}” đã bị xoá hoặc bị sửa. Có thể là do Git, do build hoặc do chính bạn, nên PUNI để nguyên như hiện tại; bản trước đó nằm ở {place}: {names}")));
        out.extend(lost.map(|names| say!("PUNI was closed while a command was still running, and by then files under the rule “{said}” had been deleted or changed. PUNI has no copy of them: {names}", "PUNI bị tắt giữa lúc một lệnh còn chạy, và lúc đó có tệp thuộc quy tắc “{said}” đã bị xoá hoặc bị sửa. PUNI không giữ được bản sao của các tệp này: {names}")));
        out.extend(here.map(|names| say!("PUNI was closed while a command was still running, and by then files under the rule “{said}” had been deleted or changed. PUNI still has a copy of them, but could not write it anywhere this time; the disk may be full. Free some space, then quit PUNI and start it again: it will try once more. {names}", "PUNI bị tắt giữa lúc một lệnh còn chạy, và lúc đó có tệp thuộc quy tắc “{said}” đã bị xoá hoặc bị sửa. PUNI vẫn còn giữ bản sao của các tệp này, nhưng lần này chưa ghi ra đâu được, có thể vì ổ đĩa đã đầy. Bạn giải phóng bớt dung lượng rồi thoát hẳn PUNI và mở lại, PUNI sẽ thử trả lại lần nữa: {names}")));
    }
    (out, waits)
}

/// Goes through what earlier runs of PUNI have left, once at the start, and tells
/// what the owner has to know.
pub(super) fn put_back_left() -> Vec<String> {
    let (all, aside): (PathBuf, LazyCell<PathBuf>) = (saved_folder(), LazyCell::new(aside_folder));
    let mut out = Vec::new();
    // (No links: nobody but PUNI makes folders there.)
    for d in fs::read_dir(&all).into_iter().flatten().flatten().filter(|d| d.file_type().is_ok_and(|t| t.is_dir()) && !d.file_name().to_string_lossy().starts_with(RUN.as_str())) {
        let (told, waits) = put_back_from(&d.path(), &aside);
        out.extend(told);
        if !waits {
            let _ = fs::remove_dir_all(d.path());
        }
    }
    let told = all.join("told.txt");
    if let Ok(text) = fs::read_to_string(&told) {
        let _ = fs::remove_file(&told);
        out.extend(Some(text.trim().to_string()).filter(|t| !t.is_empty()));
    }
    let _ = fs::remove_dir(&all);
    out
}

/// Keeps for the next start what the owner is to hear: PUNI is ending.
pub(super) fn tell_later(notice: &str) {
    use std::io::Write;
    let all = saved_folder();
    let file = fs::create_dir_all(&all).and_then(|_| fs::OpenOptions::new().create(true).append(true).open(all.join("told.txt")));
    let _ = file.and_then(|mut f| f.write_all(format!("{notice}\n\n").as_bytes()));
}

/// A folder of this command's own for files that must not be where they are: what
/// a notice names in there is that file, not one another command put there in the
/// same second.
fn aside_folder() -> PathBuf {
    let all = crate::config::data_dir().join("put-aside");
    let _ = fs::create_dir_all(&all);
    let now = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let more = (2..100).map(|n| format!("{now}-{n}"));
    let new = std::iter::once(now.clone()).chain(more).map(|n| all.join(n)).find(|d| fs::create_dir(d).is_ok());
    new.unwrap_or_else(|| all.join(&now))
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

/// `there`, or a name beside it that is still free.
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
