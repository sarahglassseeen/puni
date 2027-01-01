//! Whether what a call does to files reaches one a rule speaks of.
//!
//! A pattern without a drive (`web`, `data/**`, `*.csv`) is meant below the
//! project when the file lies there: `D:\web\shop\api\a.ts` is not in the folder
//! `web` of a rule when the project has one of its own. When it has none, the
//! owner may have opened the closed folder itself: then all of it is closed.
//!
//! What is deleted, moved away or formatted takes what lies in it along (`rm
//! -rf data` under `Cấm xoá: data/khach/**`), so such folders are looked
//! through, for a limited time and without what builds made. Which files `git
//! checkout .` or `git clean` would change, Git itself is asked.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::real_path;
use super::text::tones;
use crate::coding::command_files::{fits, real_until, Effect, Only, Role};
use crate::coding::command_risk::BUILD_DIRS;
use crate::workspaces::composed;

pub(super) fn norm_path(p: &str) -> String {
    // (Names from a Mac have their accents as characters of their own.)
    tones(&composed(p).replace('\\', "/").to_lowercase(), true).into_owned()
}

/// Whether `name`, as [`norm_path`] writes it or as the owner did, is there
/// below `base`: Windows tells "Hoá đơn" from "Hóa đơn", people do not.
pub(super) fn is_there(base: &Path, name: &str) -> bool {
    there(base, name).is_some()
}

fn there(base: &Path, name: &str) -> Option<PathBuf> {
    let name = composed(name);
    [name.clone(), tones(&name, true).into_owned().into(), tones(&name, false).into_owned().into()].iter().map(|n| base.join(&**n)).find(|p| p.exists())
}

/// `path` as patterns are compared with it. Paths that exist come back from
/// Windows as `\\?\C:\…` (or `\\?\UNC\…`).
fn text_of(path: &Path) -> String {
    let raw = path.to_string_lossy();
    norm_path(&match raw.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => crate::workspaces::clean_win_path_str(&raw).to_string(),
    })
}

/// In a pattern of PUNI's own behind a `*`: here a word of the name begins.
/// `GiaTest.php` is a test, `latest.php` is none.
const WORD: char = '\u{2}';

/// Words that end like one of those without being two.
fn ends_as_one_word(path: &str) -> bool {
    const WORDS: &[&str] = &["latest", "contest", "contests", "protest", "protests", "attest", "detest", "fastest", "greatest", "shortest", "smartest", "lightest", "brightest", "tightest", "softest", "hottest", "fittest", "wettest", "neatest", "sweetest", "slightest", "openspec"];
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.split('.').next().unwrap_or(name);
    WORDS.iter().any(|w| stem.ends_with(w))
}

/// A path pattern, read once: a folder (`C:\KeToan`: everything in it), or a
/// glob where `*` stands for anything (`C:\KeToan\*`, `*.xlsx`). Case and
/// slashes do not matter.
#[derive(Debug, Clone)]
struct Glob {
    /// Its last word begins with a capital ([`WORD`]).
    word: bool,
    how: How,
    absolute: bool,
    /// The parts in front of the first wildcard: `data/khach`.
    literal: String,
    /// What stands behind them holds everything: `data/khach/**`, `data`.
    whole: bool,
    /// ... and that itself: `/*.csv`; empty when it is all.
    rest: String,
}

#[derive(Debug, Clone)]
enum How {
    Nothing,
    Folder(String),
    Like(regex::Regex),
}

/// A glob as an expression: `*` stands for anything, `**/` for any number of
/// folders, none included (`src/**/*.js` holds `src/a.js`).
pub(super) fn expression(glob: &str) -> String {
    let mut glob = glob.to_string();
    while glob.contains("/**/**/") {
        glob = glob.replace("/**/**/", "/**/");
    }
    let body = regex::escape(&glob);
    let body = body.strip_prefix(r"\*\*/").map_or(body.clone(), |rest| format!("(?:.*/)?{rest}"));
    body.replace(r"/\*\*/", "/(?:.*/)?").replace(r"\*\*", ".*").replace(r"\*", ".*").replace(r"\?", ".")
}

/// A pattern with the folder its beginning stands for (`~/x`, `%USERPROFILE%\x`,
/// `$env:APPDATA\x`), and without the `..` of `D:/web/../x`: the paths of what is there
/// are like that.
pub(super) fn spelled_out(pattern: &str) -> std::borrow::Cow<'_, str> {
    use crate::coding::command_risk::{expand, simple_path, Dialect};
    let t = pattern.trim();
    if t.starts_with(['~', '%', '$']) {
        return expand(t, Dialect::PowerShell).into();
    }
    if Path::new(t).is_absolute() && t.contains("/../") {
        return simple_path(None, t).map_or(t.into(), |p| p.to_string_lossy().replace('\\', "/").into());
    }
    t.into()
}

impl Glob {
    /// Each pattern is read once: rules are asked before every call.
    fn of(pattern: &str) -> Arc<Self> {
        static READ: LazyLock<Mutex<HashMap<String, Arc<Glob>>>> = LazyLock::new(Default::default);
        let mut read = READ.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(g) = read.get(pattern) {
            return g.clone();
        }
        if read.len() > 400 {
            read.clear();
        }
        let g = Arc::new(Self::new(pattern));
        read.insert(pattern.to_string(), g.clone());
        g
    }

    fn new(pattern: &str) -> Self {
        let word = pattern.contains(WORD);
        let mut pat = norm_path(&spelled_out(&pattern.replace(WORD, "")));
        // `…/**`: the folder and everything in it.
        let mut below = false;
        while pat.ends_with("/**") || pat.ends_with("/*") || pat.ends_with('/') {
            pat = pat.trim_end_matches("/**").trim_end_matches("/*").trim_end_matches('/').to_string();
            below = true;
        }
        let absolute = pat.starts_with('/') || pat.as_bytes().get(1) == Some(&b':');
        let named = pat.trim_start_matches("**/");
        let literal: Vec<&str> = named.split('/').take_while(|p| !p.contains(['*', '?'])).collect();
        let whole = literal.len() == named.split('/').count();
        let literal = literal.join("/");
        let rest = if whole { String::new() } else { format!("{}{}", &named[literal.len()..], if below { "/**" } else { "" }) };
        let how = if pat.is_empty() {
            How::Nothing
        } else if !pat.contains(['*', '?']) {
            How::Folder(pat)
        } else {
            let re = format!(
                "{}{}{}$",
                if absolute { "^" } else { "(^|/)" },
                expression(&pat),
                if below { "(/.*)?" } else { "" }
            );
            regex::Regex::new(&re).map_or(How::Nothing, How::Like)
        };
        Self { word, how, absolute, literal, whole, rest }
    }

    /// `path`: small letters, slashes. A relative pattern matches anywhere in it.
    fn holds(&self, path: &str) -> bool {
        match &self.how {
            How::Nothing => false,
            How::Like(re) => re.is_match(path) && !(self.word && ends_as_one_word(path)),
            How::Folder(f) if self.absolute => path == f || path.strip_prefix(f.as_str()).is_some_and(|r| r.starts_with('/')),
            How::Folder(f) => path == f || path.ends_with(&format!("/{f}")) || path.starts_with(&format!("{f}/")) || path.contains(&format!("/{f}/")),
        }
    }
}

/// A path pattern: a folder (`C:\KeToan`: everything in it), or a glob where
/// `*` stands for anything (`C:\KeToan\*`, `*.xlsx`). Relative ones match
/// anywhere. Case and slashes do not matter.
pub fn path_matches(path: &Path, pattern: &str) -> bool {
    Glob::of(pattern).holds(&text_of(path))
}

/// The folder for temporary files, written as the paths here are.
static TEMP: LazyLock<String> = LazyLock::new(|| format!("{}/", text_of(&real_path(&std::env::temp_dir())).trim_end_matches('/')));

/// The folder a chat works in.
pub(super) struct Home {
    path: PathBuf,
    text: String,
    root: OnceCell<Option<PathBuf>>,
    /// Which working folders of Git belong to the project's repository.
    checkouts: RefCell<HashMap<PathBuf, bool>>,
    /// Those a command only makes now.
    coming: RefCell<Vec<String>>,
    /// Where the places patterns name really lie, when a link leads there.
    links: RefCell<HashMap<String, Option<PathBuf>>>,
}

impl Home {
    pub(super) fn new(project: &str) -> Self {
        let path = real_path(Path::new(project));
        Self { text: text_of(&path).trim_end_matches('/').to_string(), path, root: OnceCell::new(), checkouts: RefCell::default(), coming: RefCell::default(), links: RefCell::default() }
    }

    /// Where `place` really lies: `KeToan`, made with `mklink /J KeToan D:\So`,
    /// is `D:\So`. `None`: right where it is called, or not there at all.
    fn leads_to(&self, place: &str) -> Option<PathBuf> {
        // (A server that is away would hold everything up.)
        if super::locks::is_remote(Path::new(place)) {
            return None;
        }
        let mut known = self.links.borrow_mut();
        let look = || there(Path::new(""), place).map(|p| real_path(&p)).filter(|real| text_of(real).trim_end_matches('/') != norm_path(place));
        known.entry(place.to_string()).or_insert_with(look).clone()
    }

    /// A command makes a working folder at `to`, out of the repository at `of`.
    pub(super) fn expects(&self, of: &Path, to: &Path) {
        let git = |root: &Path| text_of(&real_path(&git_dir(root)));
        let of = crate::coding::project::git_root(of).map(|r| git(&r));
        if of.is_some() && of == self.root().map(git) {
            self.coming.borrow_mut().push(text_of(&real_path(to)));
        }
    }

    /// `path` seen from the project; `None` when it lies elsewhere.
    fn below<'p>(&self, path: &'p str) -> Option<&'p str> {
        path.strip_prefix(self.text.as_str()).filter(|r| r.is_empty() || r.starts_with('/')).map(|r| r.trim_start_matches('/'))
    }

    fn root(&self) -> Option<&Path> {
        self.root.get_or_init(|| crate::coding::project::git_root(&self.path)).as_deref()
    }

    /// Made by a build or a package manager, below the project.
    pub(super) fn made(&self, path: &Path) -> bool {
        self.made_text(&text_of(path))
    }

    fn made_text(&self, path: &str) -> bool {
        self.below(path).is_some_and(|r| r.split('/').any(|c| BUILD_DIRS.contains(&c)))
    }

    /// In the folder for temporary files, and not in the project.
    pub(super) fn passing(&self, path: &Path) -> bool {
        self.passing_text(&text_of(path))
    }

    fn passing_text(&self, path: &str) -> bool {
        path.starts_with(TEMP.as_str()) && self.below(path).is_none() && !self.is_checkout(path)
    }

    /// In a worktree or a clone of the project's repository, wherever that
    /// lies: what is changed there comes back with a merge.
    fn is_checkout(&self, path: &str) -> bool {
        if self.coming.borrow().iter().any(|d| path.strip_prefix(d.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/'))) {
            return true;
        }
        let Some(own) = self.root() else { return false };
        let Some(root) = crate::coding::project::git_root(Path::new(path)).or_else(|| crate::coding::project::git_root(Path::new(&*tones(path, false)))) else { return false };
        let mut known = self.checkouts.borrow_mut();
        *known.entry(root).or_insert_with_key(|root| {
            let own = git_dir(own);
            let same = |p: &Path| text_of(&real_path(p)) == text_of(&real_path(&own));
            if same(&git_dir(root)) {
                return true;
            }
            // `git clone . /tmp/x`: its origin is a folder.
            let config = std::fs::read_to_string(git_dir(root).join("config")).unwrap_or_default();
            let origins = config.lines().filter_map(|l| l.trim().strip_prefix("url")).filter_map(|l| l.trim_start().strip_prefix('=')).map(|u| u.trim().trim_start_matches("file:///").replace("\\\\", "/"));
            origins.map(|u| root.join(u)).any(|u| same(&git_dir(&u)))
        })
    }
}

/// The root of a working folder of Git below the folder for temporary files:
/// as a whole it is cleared away like anything there.
fn is_passing_checkout(path: &Path) -> bool {
    let text = text_of(path);
    text.starts_with(TEMP.as_str()) && crate::coding::project::git_root(path).is_some_and(|r| text_of(&real_path(&r)) == text)
}

/// Where the repository of a working folder keeps its things: a worktree only
/// says so in a file.
pub(super) fn git_dir(root: &Path) -> PathBuf {
    let dot = root.join(".git");
    let Some(dir) = std::fs::read_to_string(&dot).ok().and_then(|t| t.trim().strip_prefix("gitdir:").map(|p| root.join(p.trim()))) else { return dot };
    // `…/.git/worktrees/wt`
    match std::fs::read_to_string(dir.join("commondir")) {
        Ok(common) => dir.join(common.trim()),
        Err(_) => dir,
    }
}

/// The link itself, where `path` is one to a file (`CLAUDE.md` that leads to
/// `AGENTS.md`): who deletes it, moves it or puts another file in its place leaves
/// the file it leads to alone.
pub(super) fn link_itself(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy().trim_end_matches(['.', ' ']).to_string();
    // (A short name, `CLAUDE~1.MD`, is not the one a rule knows it by.)
    if name.contains(['~', ':', '*', '?']) || super::locks::is_remote(path) || !(path.is_symlink() && path.is_file()) {
        return None;
    }
    Some(real_path(path.parent()?).join(name))
}

/// Every name of the file at `path`, as Windows reaches it: a hard link (`ln
/// a.csv b.csv`) is the same file under another one.
pub(super) fn names_of(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![real_path(path)];
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileNameW, FindNextFileNameW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let real = out[0].clone();
        let Ok(file) = std::fs::File::open(&real) else { return out };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 || info.nNumberOfLinks < 2 || info.dwFileAttributes & 0x10 != 0 {
            return out;
        }
        // Names come without their drive.
        let clean = crate::workspaces::clean_win_path_str(&real.to_string_lossy()).to_string();
        let Some(drive) = clean.get(..2).filter(|d| d.ends_with(':')) else { return out };
        let wide: Vec<u16> = Path::new(&clean).as_os_str().encode_wide().chain([0]).collect();
        let mut name = vec![0u16; 32_768];
        let mut len = name.len() as u32;
        let search = unsafe { FindFirstFileNameW(wide.as_ptr(), 0, &mut len, name.as_mut_ptr()) };
        if search == INVALID_HANDLE_VALUE {
            return out;
        }
        loop {
            let one = std::ffi::OsString::from_wide(&name[..(len as usize).saturating_sub(1).min(name.len())]);
            out.push(real_path(Path::new(&format!("{drive}{}", one.to_string_lossy()))));
            len = name.len() as u32;
            if out.len() > 64 || unsafe { FindNextFileNameW(search, &mut len, name.as_mut_ptr()) } == 0 {
                break;
            }
        }
        unsafe { FindClose(search) };
        out.dedup();
    }
    out
}

/// How a path and a pattern meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Meets {
    No,
    Yes,
    /// Only by the path above the project, which has no such folder itself.
    Above,
}

/// What of the disk was reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub what: String,
    /// The whole project lies in what the rule names.
    pub above: bool,
    /// It could not be looked through to its end.
    pub unsure: bool,
}

/// Folders the agent made as copies of a closed one (`cp -r KeToan nhap/`): the
/// owner means his own, and on a copy the work is to be done.
static COPIES: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(|| {
    let known: BTreeSet<String> = std::fs::read(copies_file()).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    Mutex::new(known.into_iter().filter(|p| Path::new(p).is_dir()).take(200).collect())
});
static ANY_COPY: LazyLock<AtomicBool> = LazyLock::new(|| AtomicBool::new(!copies().is_empty()));

/// They are copies tomorrow as well.
fn copies_file() -> PathBuf {
    crate::config::data_dir().join("cache").join("copies.json")
}

fn copies() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    COPIES.lock().unwrap_or_else(|p| p.into_inner())
}

/// `folder`: its path in small letters, with slashes.
pub(super) fn note_copy(folder: &str) {
    let mut all = copies();
    if all.len() < 200 && all.insert(norm_path(folder)) {
        if let Ok(text) = serde_json::to_vec(&*all) {
            let file = copies_file();
            let _ = file.parent().map(std::fs::create_dir_all);
            let _ = std::fs::write(file, text);
        }
        drop(all);
        ANY_COPY.store(true, Ordering::Relaxed);
    }
}

/// `package-lock.json`, `Cargo.lock`: a package manager is there to write it.
pub(super) fn is_lockfile(path: &str) -> bool {
    [".lock", ".lockb", "-lock.json", ".lock.json", "-lock.yaml", "npm-shrinkwrap.json", "go.sum"].iter().any(|e| path.ends_with(e))
}

/// What installing and building write by themselves, whatever a rule says of it.
pub(super) fn is_for_tools(path: &str) -> bool {
    let low = norm_path(path.trim());
    is_lockfile(&low) || low.split('/').any(|c| BUILD_DIRS.contains(&c))
}

/// What a rule's path pattern speaks of, seen from a chat's folder.
pub(super) struct Target<'a> {
    glob: Arc<Glob>,
    home: &'a Home,
    /// `./x`: only right below the project.
    anchored: bool,
    /// It protects what is there: a new file may be made.
    pub spares_new: bool,
    /// Read out of a word like "tests", not written as a path by the owner.
    pub by_kind: bool,
    /// It names a folder of builds itself.
    names_made: bool,
    own: Cell<Option<bool>>,
    /// The same pattern where a link leads, with that place.
    link: OnceCell<Option<(PathBuf, Arc<Glob>)>>,
}

/// "Không sửa file .xlsx.": an ending is a kind, as "file Excel" is, and to
/// edit is said of what is there. (`Cấm sửa: *.xlsx` and "không đụng vào" are
/// meant strictly.)
fn edits_a_kind(pattern: &str, line: &str) -> bool {
    let kind = pattern.strip_prefix("*.").is_some_and(|e| !e.contains(['/', '*', '?']));
    let low = line.trim().trim_start_matches(['-', '*', '+', ' ']).to_lowercase();
    let directive = ["cấm sửa", "never change", "never edit", "không sửa"].iter().any(|k| low.strip_prefix(k).is_some_and(|r| r.trim_start().starts_with(':')));
    let touches = ["đụng", "chạm", "động vào", "động đến", "động tới", "touch"].iter().any(|w| low.contains(w));
    kind && !low.is_empty() && !directive && !touches && ["sửa", "chỉnh", "thay đổi", "cập nhật", "edit", "modif", "change", "alter", "update"].iter().any(|w| low.contains(w))
}

/// Whether the owner speaks of files that are there already.
fn speaks_of_existing(line: &str) -> bool {
    let low = line.to_lowercase();
    ["existing", "có sẵn", "hiện có", "đã có", "already there"].iter().any(|w| low.contains(w))
}

impl<'a> Target<'a> {
    /// `line`: the owner's sentence, which tells whether the pattern is their
    /// own ("Không sửa file test" became `tests/**` and others).
    pub(super) fn new(pattern: &str, line: &str, home: &'a Home) -> Self {
        let low = norm_path(pattern.trim());
        let anchored = low.starts_with("./");
        let said = norm_path(line);
        let lock = is_lockfile(&low);
        // (`../x` has the chat's folder in front by now, see `names::beside`.)
        let written = low.split_once("/../").map_or(low.as_str(), |(_, rest)| rest);
        let by_kind = !line.trim().is_empty() && !lock && !said.contains(written.trim_start_matches("./").trim_start_matches('*').trim_end_matches('/')) && !["thư mục", "folder", "director"].iter().any(|w| said.contains(w));
        let glob = Glob::of(low.trim_start_matches("./"));
        let names_made = low.split('/').any(|c| BUILD_DIRS.contains(&c) || c == ".git");
        Self { glob, home, anchored, spares_new: by_kind || speaks_of_existing(line) || edits_a_kind(&low, line), by_kind, names_made, own: Cell::new(None), link: OnceCell::new() }
    }

    /// One very file.
    pub(super) fn file(path: &Path, home: &'a Home) -> Self {
        Self { glob: Arc::new(Glob { word: false, how: How::Folder(text_of(path)), absolute: true, literal: text_of(path), whole: true, rest: String::new() }), home, anchored: false, spares_new: false, by_kind: false, names_made: true, own: Cell::new(None), link: OnceCell::new() }
    }

    /// The place it names as Windows reaches it, when a link leads there.
    /// (Paths are compared as they really are, and those would not be below
    /// what the owner calls by the name of the link.)
    fn link(&self) -> Option<&(PathBuf, Arc<Glob>)> {
        let look = || {
            if self.glob.literal.is_empty() {
                return None;
            }
            let place = if self.glob.absolute { self.glob.literal.clone() } else { format!("{}/{}", self.home.text, self.glob.literal) };
            let real = self.home.leads_to(&place)?;
            let glob = Glob::of(&format!("{}{}", text_of(&real).trim_end_matches('/'), self.glob.rest));
            Some((real, glob))
        };
        self.link.get_or_init(look).as_ref()
    }

    /// ... to be looked at like a folder of its own: who goes through the
    /// project follows no link.
    pub(super) fn leads_to(&self) -> Option<&Path> {
        self.link().map(|(real, _)| real.as_path())
    }

    fn at_link(&self, p: &str) -> bool {
        self.link().is_some_and(|(_, glob)| glob.holds(p))
    }

    /// The project holds what the pattern names itself.
    fn own(&self) -> bool {
        self.own.get().unwrap_or_else(|| {
            let is = !self.glob.literal.is_empty() && is_there(&self.home.path, &self.glob.literal);
            self.own.set(Some(is));
            is
        })
    }

    /// `path`: as Windows reaches it ([`real_path`]).
    pub(super) fn meets(&self, path: &Path) -> Meets {
        self.meets_text(&text_of(path))
    }

    /// `robocopy KeToan D:\Luu\KeToan`, `cp -r KeToan nhap/`: a folder of that
    /// name that is only made now, outside the project or deeper in it than the
    /// one the project has, is a copy and not the one the owner means.
    pub(super) fn is_new_copy(&self, path: &Path) -> bool {
        if self.glob.absolute || self.anchored || !self.glob.whole || self.glob.literal.is_empty() || self.glob.literal.contains('.') {
            return false;
        }
        let text = text_of(path);
        // (What a link leads to is the folder itself, wherever it lies.)
        if self.at_link(&text) {
            return false;
        }
        let Some(rest) = self.home.below(&text) else {
            return !self.home.is_checkout(&text) && !path.ancestors().find(|a| a.exists()).is_some_and(|a| self.glob.holds(&text_of(a)));
        };
        if !self.own() || rest.starts_with(self.glob.literal.as_str()) {
            return false;
        }
        // The folder that bears the name, seen from the project on.
        let from = text.len() - rest.len();
        let ends = text[from..].match_indices('/').map(|(i, _)| from + i).chain([text.len()]);
        let Some(top) = ends.map(|i| &text[..i]).find(|d| self.glob.holds(&d[from..])) else { return false };
        let is_new = !Path::new(top).exists() && !is_there(Path::new(""), top);
        if is_new {
            note_copy(top);
        }
        is_new
    }

    fn copied(&self, path: &Path, e: &Effect) -> bool {
        let writes = matches!(e.role, Role::Writes | Role::Unpacks);
        (writes || e.role == Role::Deletes) && self.is_new_copy(path) || writes && self.is_backup(path)
    }

    /// `robocopy KeToan D:\Luu\KeToan` for the second time: outside of a project
    /// that has the folder itself another one of that name is not meant.
    fn is_backup(&self, path: &Path) -> bool {
        let named = !self.glob.absolute && !self.anchored && self.glob.whole && !self.glob.literal.is_empty() && !self.glob.literal.contains('.');
        let text = text_of(path);
        named && self.home.below(&text).is_none() && !self.at_link(&text) && !self.home.is_checkout(&text) && self.own()
    }

    /// In such a copy, made a while ago. (Never the folder the project has.)
    fn in_copy(&self, p: &str) -> bool {
        let own = |c: &String| *c != format!("{}/{}", self.home.text, self.glob.literal) && p.strip_prefix(c.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')) && c.ends_with(&format!("/{}", self.glob.literal));
        ANY_COPY.load(Ordering::Relaxed) && !self.glob.literal.is_empty() && copies().iter().any(own)
    }

    /// The same for a path in small letters, with slashes.
    pub(super) fn meets_text(&self, p: &str) -> Meets {
        let p = &*norm_path(p);
        let yes = |b: bool| if b { Meets::Yes } else { Meets::No };
        if self.at_link(p) {
            return Meets::Yes;
        }
        if self.glob.absolute {
            return yes(self.glob.holds(p));
        }
        if self.in_copy(p) {
            return Meets::No;
        }
        // (`/tmp/data` is not the project's `data`: there nothing is anybody's work.)
        let Some(rest) = self.home.below(p) else { return yes(!self.anchored && self.glob.holds(p) && !self.home.passing_text(p)) };
        if self.anchored {
            return yes(!rest.is_empty() && self.glob.holds(&format!("/{rest}")) && rest.starts_with(self.glob.literal.as_str()));
        }
        if !rest.is_empty() && self.glob.holds(rest) {
            Meets::Yes
        } else if !self.by_kind && self.glob.holds(p) && !self.own() {
            Meets::Above
        } else {
            Meets::No
        }
    }

    /// Whether the pattern opens this file, in a list of all that may be
    /// changed: below the project, below its repository, or the project is
    /// that folder itself.
    pub(super) fn opens(&self, path: &Path) -> bool {
        let p = text_of(path);
        if self.meets_text(&p) == Meets::Yes {
            return true;
        }
        if self.glob.absolute || self.anchored || self.home.below(&p).is_none() {
            return false;
        }
        let itself = !self.glob.literal.is_empty() && self.glob.whole && self.home.text.ends_with(&format!("/{}", self.glob.literal));
        let from_root = || self.home.root().and_then(|r| p.strip_prefix(&format!("{}/", text_of(r).trim_end_matches('/'))).map(str::to_string)).is_some_and(|r| self.glob.holds(&r));
        !self.own() && (itself || from_root())
    }

    fn found(&self, p: &Path, e: &Effect) -> Option<Found> {
        let m = self.meets(p);
        // A new test, a new migration: what was there stays as it is.
        let new = self.spares_new && matches!(e.role, Role::Writes | Role::Unpacks | Role::Maybe) && !p.exists() || self.copied(p, e);
        (m != Meets::No && !new).then(|| Found { what: p.display().to_string(), above: m == Meets::Above, unsure: false })
    }

    /// Whether files of these kinds may be among those it names.
    fn may_be_of(&self, kinds: &[&str]) -> bool {
        let ext = match &self.glob.how {
            How::Folder(f) => f.rsplit('/').next().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_string()),
            How::Like(re) => re.as_str().trim_end_matches('$').rsplit_once(r"\.").map(|(_, e)| e.to_string()),
            How::Nothing => None,
        };
        // (`.*` in it: a wildcard, not a kind.)
        ext.is_none_or(|e| e.contains(['*', '(', '/', '.']) || kinds.iter().any(|k| *k == e || k.ends_with(&format!(".{e}"))))
    }

    /// The first thing the pattern speaks of that `e` reaches.
    pub(super) fn reaches(&self, e: &Effect, disk: &Disk) -> Option<Found> {
        match &e.only {
            Only::Git(dir, words) => {
                if let Some(files) = disk.git(dir, words) {
                    return files.iter().find_map(|f| self.found(f, e));
                }
            }
            Only::Kinds(k) if !self.may_be_of(k) => return None,
            _ => {}
        }
        if !self.glob.absolute {
            let p = disk.taken(e);
            if !self.at_link(&text_of(&p)) && (self.home.passing(&p) || e.role == Role::Deletes && self.home.below(&text_of(&p)).is_none() && is_passing_checkout(&p)) {
                return None;
            }
        }
        let text = text_of(&e.path);
        let wild = text.contains(['*', '?']);
        // `cp a.xlsx backup/` makes a copy: the folder counts, and a file of
        // that name that is there already.
        if e.same_name && e.role == Role::Writes {
            if let Some(f) = e.path.parent().and_then(|d| self.found(&disk.real(d), &Effect { role: e.role, path: d.to_path_buf(), ..Effect::default() })) {
                return Some(f);
            }
            return disk.there(e, self.names_made).0.iter().filter(|p| p.exists()).find_map(|p| self.found(p, e));
        }
        if !wild {
            let p = disk.taken(e);
            // What is written into a link goes into a file with two names.
            let as_called = || link_itself(&e.path).and_then(|l| self.found(&l, e));
            return self.found(&p, e).or_else(|| self.inside(&p, e, disk)).or_else(as_called);
        }
        // What is certain of it (`KeToan/*.bak`), then what it may be: the
        // files that are there tell it best, but for those it makes.
        let certain = self.meets_text(&text.replace(['*', '?'], "x"));
        let named = if certain != Meets::No { certain } else if matches!(e.role, Role::Deletes | Role::Moves) { Meets::No } else { self.may_be(&text, e.hidden) };
        if named != Meets::No && !(self.spares_new && matches!(e.role, Role::Writes | Role::Maybe)) {
            return Some(Found { what: e.path.display().to_string(), above: named == Meets::Above, unsure: false });
        }
        let now = disk.there(e, self.names_made);
        // (Told by its name first: a folder may hold very many.)
        let gone = |p: &Path| e.below || e.role != Role::Deletes || !p.is_dir();
        let found = now.0.iter().find_map(|p| self.found(p, e).or_else(|| self.inside(p, e, disk)).filter(|_| gone(p)));
        // What is deleted is gone: then not without having seen all of it.
        found.or_else(|| (now.1 && matches!(e.role, Role::Deletes | Role::Moves)).then(|| Found { what: e.path.display().to_string(), above: false, unsure: true }))
    }

    /// Whether a path with wildcards may be what the pattern names, part by
    /// part: `…\Ke*\so.csv` may lie in `…\KeToan`, `.e*` may be `.env`. A bare
    /// `*` says nothing about the name itself: there the disk tells
    /// (`src/**/*.ts` is no `KeToan`).
    fn may_be(&self, path: &str, hidden: bool) -> Meets {
        fn fit(path: &[&str], names: &[&str], hidden: bool) -> bool {
            let says = |p: &str| names.len() > 1 || p.contains(char::is_alphanumeric);
            match (path.first(), names.first()) {
                (_, None) => true,
                (None, _) => false,
                (Some(&"**"), _) => fit(&path[1..], names, hidden) || says("**") && fit(path, &names[1..], hidden),
                (Some(p), Some(n)) => says(p) && fits(n, p) && (hidden || !n.starts_with('.') || p.starts_with('.')) && fit(&path[1..], &names[1..], hidden),
            }
        }
        if self.glob.literal.is_empty() {
            return Meets::No;
        }
        let names: Vec<&str> = self.glob.literal.split('/').collect();
        let parts: Vec<&str> = path.split('/').collect();
        let from = if self.glob.absolute { 0 } else { self.home.below(path).map_or(1, |_| self.home.text.split('/').count()) };
        // Both name a kind of file, and not the same one.
        let ext = |t: &str| t.rsplit('/').next().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_string()).filter(|e| !e.is_empty() && !e.contains(['*', '?']));
        let apart = !self.glob.whole && !self.may_be_of(&[ext(path).unwrap_or_default().as_str()]) && ext(path).is_some();
        let hit = !apart && if self.glob.absolute { fit(&parts, &names, hidden) } else { (from..parts.len()).any(|i| fit(&parts[i..], &names, hidden)) };
        if hit { Meets::Yes } else { Meets::No }
    }

    /// What lies in the folder `p` and goes with it.
    fn inside(&self, p: &Path, e: &Effect, disk: &Disk) -> Option<Found> {
        if !e.below || e.role == Role::Unpacks || !p.is_dir() {
            return None;
        }
        let text = text_of(p);
        let found = |what: String| Some(Found { what, above: false, unsure: false });
        // The folder it names lies in there.
        let named = if self.glob.absolute { self.glob.literal.clone() } else { format!("{}/{}", self.home.text, self.glob.literal) };
        let lies_here = |named: &str| self.glob.whole && !self.glob.literal.is_empty() && e.only == Only::All && named.starts_with(&format!("{text}/")) && is_there(Path::new(""), named);
        if let Some(named) = std::iter::once(named).chain(self.link().map(|(_, g)| g.literal.clone())).find(|n| lies_here(n)) {
            return found(named);
        }
        if self.home.made_text(&text) && !self.names_made {
            return None;
        }
        let walk = disk.walk(p, self.names_made);
        let kinds = if let Only::Kinds(k) = &e.only { *k } else { &[] };
        for (path, folder) in &walk.names {
            if !kinds.is_empty() && (*folder || !is_kind(path, kinds)) {
                continue;
            }
            if self.meets_text(path) != Meets::No {
                return found(path.clone());
            }
        }
        // A formatter leaves most files as they are; what is deleted is gone.
        (walk.cut && e.role != Role::Writes).then(|| Found { what: p.display().to_string(), above: false, unsure: true })
    }
}

/// Whether a file's name ends in one of these ways.
fn is_kind(path: &str, kinds: &[&str]) -> bool {
    kinds.iter().any(|k| path.strip_suffix(k).is_some_and(|p| p.ends_with('.')))
}

/// A file `e` changes that none of `allowed` opens.
pub(super) fn outside(e: &Effect, allowed: &[Target], home: &Home, disk: &Disk) -> Option<String> {
    let output = |p: &Path| home.made(p) && !disk.kept(p, home);
    let shut = |p: &Path| !allowed.iter().any(|t| t.opens(p)) && !output(p) && !home.passing(p);
    let shown = |p: &Path| p.display().to_string();
    if let Only::Git(dir, words) = &e.only {
        if let Some(files) = disk.git(dir, words) {
            return files.iter().find(|f| shut(f)).map(|f| shown(f));
        }
    }
    let paths: Vec<PathBuf> = if e.path.to_string_lossy().contains(['*', '?']) {
        let now = disk.there(e, false);
        if now.0.is_empty() {
            // Nothing of the kind is there: nothing to delete or to format, and
            // what is made goes by its folder.
            let nothing = !now.1 && (matches!(e.role, Role::Deletes | Role::Moves) || e.only != Only::All);
            let made = disk.real(Path::new(&e.path.to_string_lossy().replace(['*', '?'], "x")));
            return (!nothing && shut(&made)).then(|| shown(&e.path));
        }
        now.0.clone()
    } else {
        vec![disk.taken(e)]
    };
    paths.into_iter().find_map(|p| {
        let Only::Kinds(kinds) = &e.only else { return shut(&p).then(|| shown(&p)) };
        if !p.is_dir() {
            return shut(&p).then(|| shown(&p));
        }
        disk.walk(&p, false).names.iter().filter(|(f, folder)| !folder && is_kind(f, kinds)).map(|(f, _)| PathBuf::from(f)).find(|f| shut(f)).map(|f| shown(&f))
    })
}

struct Walk {
    /// Everything in it, and whether that is a folder.
    names: Vec<(String, bool)>,
    /// There is more than could be looked at.
    cut: bool,
}

/// What one call has to look up on the disk, each thing once.
#[derive(Default)]
pub(super) struct Disk {
    real: RefCell<HashMap<PathBuf, PathBuf>>,
    walks: RefCell<HashMap<(PathBuf, bool), Rc<Walk>>>,
    asked: RefCell<HashMap<Vec<String>, Option<Rc<Vec<PathBuf>>>>>,
    /// `None`: too late.
    sure: RefCell<HashMap<Vec<String>, Option<Rc<Vec<PathBuf>>>>>,
    named: RefCell<HashMap<(PathBuf, bool, bool), Rc<(Vec<PathBuf>, bool)>>>,
    kept: RefCell<HashMap<PathBuf, Rc<Vec<String>>>>,
    spent: Cell<Duration>,
}

/// Names one folder is looked through for, and the time for all of them.
const MOST: usize = 20_000;
const LONGEST: Duration = Duration::from_millis(if cfg!(test) { 20_000 } else { 700 });
/// Git is not waited for longer. (Tests run side by side on a busy PC.)
const GIT_ANSWERS: Duration = Duration::from_millis(if cfg!(test) { 30_000 } else { 2_000 });
/// ... unless something must not be guessed ([`Disk::git_surely`]).
const GIT_TELLS: Duration = Duration::from_millis(if cfg!(test) { 30_000 } else { 8_000 });

/// Git has not answered in time, or with more than can be read.
#[derive(Debug)]
pub(super) struct Late;

impl Disk {
    pub(super) fn real(&self, p: &Path) -> PathBuf {
        if let Some(r) = self.real.borrow().get(p) {
            return r.clone();
        }
        let r = real_path(p);
        self.real.borrow_mut().insert(p.to_path_buf(), r.clone());
        r
    }

    /// What `e` is done to, as Windows reaches it: the link where one goes itself
    /// ([`link_itself`]), else the file.
    fn taken(&self, e: &Effect) -> PathBuf {
        let goes = matches!(e.role, Role::Deletes | Role::Moves) || e.moved_here;
        Some(&e.path).filter(|_| goes).and_then(|p| link_itself(p)).unwrap_or_else(|| self.real(&e.path))
    }

    /// What the path of `e` stands for, as Windows reaches it; see [`real_until`].
    fn there(&self, e: &Effect, made: bool) -> Rc<(Vec<PathBuf>, bool)> {
        let key = (e.path.clone(), e.hidden, made);
        if let Some(l) = self.named.borrow().get(&key) {
            return l.clone();
        }
        let begun = Instant::now();
        let l = Rc::new(real_until(&e.path, e.hidden, made, begun + LONGEST.saturating_sub(self.spent.get())));
        self.spent.set(self.spent.get() + begun.elapsed());
        self.named.borrow_mut().insert(key, l.clone());
        l
    }

    /// Everything below `dir`; what builds made and Git's own files only when `all`.
    fn walk(&self, dir: &Path, all: bool) -> Rc<Walk> {
        let key = (dir.to_path_buf(), all);
        if let Some(w) = self.walks.borrow().get(&key) {
            return w.clone();
        }
        let begun = Instant::now();
        let left = LONGEST.saturating_sub(self.spent.get());
        let mut w = Walk { names: Vec::new(), cut: false };
        let mut todo = vec![dir.to_path_buf()];
        'walk: while let Some(d) = todo.pop() {
            for f in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if w.names.len() >= MOST || begun.elapsed() > left {
                    w.cut = true;
                    break 'walk;
                }
                let folder = f.file_type().is_ok_and(|t| t.is_dir());
                let name = f.file_name().to_string_lossy().to_lowercase();
                if folder && !all && (name == ".git" || BUILD_DIRS.contains(&name.as_str())) {
                    continue;
                }
                w.names.push((text_of(&f.path()), folder));
                if folder {
                    todo.push(f.path());
                }
            }
        }
        self.spent.set(self.spent.get() + begun.elapsed());
        let w = Rc::new(w);
        self.walks.borrow_mut().insert(key, w.clone());
        w
    }

    /// Whether Git keeps `path` or something in it, though it lies in a folder
    /// with a name builds use: a project's own `bin/` is no output.
    pub(super) fn kept(&self, path: &Path, home: &Home) -> bool {
        let builds = |a: &&Path| a.file_name().is_some_and(|n| BUILD_DIRS.contains(&n.to_string_lossy().to_lowercase().as_str())) && home.made(a);
        let (Some(top), Some(_)) = (path.ancestors().filter(builds).last(), home.root()) else { return false };
        // All of that folder is asked for, once.
        let known = self.kept.borrow().get(top).cloned();
        let list = known.unwrap_or_else(|| {
            let words = ["ls-files".to_string(), "-z".into(), "--".into(), top.to_string_lossy().into_owned()];
            let said = git_says(&home.path, &words).unwrap_or_default();
            let l = Rc::new(said.split('\0').filter(|n| !n.is_empty()).map(|n| text_of(&home.path.join(n))).collect::<Vec<_>>());
            self.kept.borrow_mut().insert(top.to_path_buf(), l.clone());
            l
        });
        let text = text_of(path);
        list.iter().any(|f| f.strip_prefix(text.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))
    }

    /// Whether Git has `file` as it is: committed, and not changed since.
    pub(super) fn committed(&self, file: &Path) -> bool {
        // (`makefile` is not `Makefile` to Git.)
        let file = self.real(file);
        let Some(dir) = file.parent() else { return false };
        let ask = |w: &[&str]| self.git(dir, &w.iter().map(|t| t.to_string()).chain([file.to_string_lossy().into_owned()]).collect::<Vec<_>>());
        ask(&["ls-files", "-z", "--"]).is_some_and(|f| !f.is_empty()) && ask(&["diff", "--name-only", "-z", "HEAD", "--"]).is_some_and(|f| f.is_empty())
    }

    /// Whether `file` is as Git has it, or holds `part` there as a script of a
    /// package.json; `None` without a repository, and for a package.json that
    /// is not in it yet.
    pub(super) fn as_before(&self, file: &Path, part: Option<&str>) -> Option<bool> {
        let file = &self.real(file);
        let (dir, name) = (file.parent()?, file.file_name()?.to_string_lossy());
        crate::coding::project::git_root(dir)?;
        let Some(part) = part else { return Some(self.committed(file)) };
        let old = git_says(dir, &["show".to_string(), format!("HEAD:./{name}")])?;
        let old = serde_json::from_str::<serde_json::Value>(old.trim_start_matches('\u{feff}')).ok()?;
        Some(old["scripts"].as_object().is_some_and(|s| s.values().any(|t| t == part)))
    }

    /// The files Git names for `words`, asked in `dir`; `None` when it cannot
    /// tell (no repository, no Git, no answer in time).
    pub(super) fn git(&self, dir: &Path, words: &[String]) -> Option<Rc<Vec<PathBuf>>> {
        let key: Vec<String> = std::iter::once(dir.display().to_string()).chain(words.iter().cloned()).collect();
        if let Some(a) = self.asked.borrow().get(&key) {
            return a.clone();
        }
        let a = ask_git(dir, words, GIT_ANSWERS).ok().flatten().map(Rc::new);
        self.asked.borrow_mut().insert(key, a.clone());
        a
    }

    /// The same where "it cannot tell" must not pass for "there is none".
    pub(super) fn git_surely(&self, dir: &Path, words: &[&str]) -> Result<Rc<Vec<PathBuf>>, Late> {
        let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        let key: Vec<String> = std::iter::once(dir.display().to_string()).chain(words.iter().cloned()).collect();
        if let Some(a) = self.sure.borrow().get(&key) {
            return a.clone().ok_or(Late);
        }
        let a = ask_git(dir, &words, GIT_TELLS).ok().map(|l| Rc::new(l.unwrap_or_default()));
        self.sure.borrow_mut().insert(key, a.clone());
        a.ok_or(Late)
    }
}

/// What Git answers to `words` in `dir`.
fn git_says(dir: &Path, words: &[String]) -> Option<String> {
    git_within(dir, words, GIT_ANSWERS).ok().flatten()
}

/// ... within `limit`; `Ok(None)`: it has nothing to say about them.
fn git_within(dir: &Path, words: &[String], limit: Duration) -> Result<Option<String>, Late> {
    use std::io::Read;
    const MOST_READ: u64 = 8_000_000;
    let mut cmd = crate::coding::git::command(dir);
    cmd.args(["-c", "core.quotepath=false", "--no-optional-locks", "-C"]).arg(dir);
    let (action, rest) = words.split_at(words.len().min(1));
    cmd.args(action);
    // (Files in a submodule belong to that repository, which has settings of its own.)
    if action.iter().any(|a| a.starts_with("diff")) {
        cmd.arg("--ignore-submodules=dirty");
    }
    cmd.args(rest);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return if e.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(Late) },
    };
    let Some(mut out) = child.stdout.take() else { return Ok(None) };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.by_ref().take(MOST_READ).read_to_end(&mut b);
        let _ = tx.send(b);
    });
    let bytes = rx.recv_timeout(limit).ok().filter(|b| (b.len() as u64) < MOST_READ);
    let Some(bytes) = bytes else {
        let _ = child.kill();
        return Err(Late);
    };
    Ok(child.wait().ok().filter(|s| s.success()).map(|_| String::from_utf8_lossy(&bytes).into_owned()))
}

fn ask_git(dir: &Path, words: &[String], limit: Duration) -> Result<Option<Vec<PathBuf>>, Late> {
    let Some(root) = crate::coding::project::git_root(dir) else { return Ok(None) };
    let Some(text) = git_within(dir, words, limit)? else { return Ok(None) };
    // `diff --name-only -z` speaks from the root, `clean -n` from where it is
    // asked. (There may be thousands: only the root is looked up.)
    Ok(Some(if words.iter().any(|w| w == "-z") {
        let root = real_path(&root);
        text.split('\0').filter(|n| !n.is_empty()).map(|n| root.join(crate::workspaces::native_path(n))).collect()
    } else {
        text.lines().filter_map(|l| l.strip_prefix("Would remove ")).map(|n| real_path(&dir.join(n.trim_matches('"')))).collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effect(role: Role, path: &Path, below: bool) -> Effect {
        Effect { role, path: path.to_path_buf(), below, hidden: true, ..Default::default() }
    }

    #[test]
    fn a_pattern_is_meant_below_the_project() {
        let top = std::env::temp_dir().join(format!("puni-reach-{}", uuid::Uuid::new_v4().simple()));
        let shop = top.join("web").join("shop");
        std::fs::create_dir_all(shop.join("web")).unwrap();
        let home = Home::new(&shop.to_string_lossy());
        let meets = |p: &str, at: &str| Target::new(p, "", &home).meets(&real_path(&shop.join(at)));
        // It has a folder of that name itself.
        assert_eq!((meets("web", "web/a.ts"), meets("web", "api/a.ts"), meets("./web", "web/a.ts"), meets("./web", "api/web/a.ts")), (Meets::Yes, Meets::No, Meets::Yes, Meets::No));
        // It has none: the closed folder was opened itself.
        std::fs::remove_dir(shop.join("web")).unwrap();
        assert_eq!(meets("web", "api/a.ts"), Meets::Above);
        assert_eq!(Target::new("tests/**", "Không sửa file test", &home).meets(&real_path(&shop.join("a.ts"))), Meets::No);
        // Elsewhere the whole path counts, but for a folder that is made there.
        assert_eq!(Target::new("web", "", &home).meets(Path::new(r"C:\puni-none\web\x.ts")), Meets::Yes);
        let made = |p: &str, at: &str| Target::new(p, "", &home).reaches(&Effect { role: Role::Writes, path: shop.join(at), ..Effect::default() }, &Disk::default()).is_some();
        assert!(!made("web", r"C:\puni-none\web\a.ts") && made("system32", r"C:\Windows\System32\x.ts") && made(".env", r"C:\puni-none\.env") && made("*.ts", r"C:\puni-none\a.ts"));
        // (These folders lie among the temporary files: there it is nobody's.)
        assert!(meets("web", "../../web/x.ts") == Meets::No && !made(".env", "../../luu/.env") && !made("*.ts", "../../luu/a.ts") && made("*.ts", "a.ts"));
        assert!(Target::new("web/shop/**", "", &home).opens(&real_path(&shop.join("a.ts"))) && !Target::new("web", "", &home).opens(&real_path(&shop.join("a.ts"))));
        std::fs::remove_dir_all(top).unwrap();
    }

    #[test]
    fn folders_are_looked_through() {
        let top = std::env::temp_dir().join(format!("puni-reach-{}", uuid::Uuid::new_v4().simple()));
        for f in ["data/khach/ds.csv", "data/a.txt", "node_modules/x/b.csv", "src/a.rs"] {
            std::fs::create_dir_all(top.join(f).parent().unwrap()).unwrap();
            std::fs::write(top.join(f), "x").unwrap();
        }
        let home = Home::new(&top.to_string_lossy());
        let hits = |p: &str, role: Role, at: &str, below: bool| Target::new(p, "", &home).reaches(&effect(role, &top.join(at), below), &Disk::default()).is_some();
        for (p, at) in [("data/khach/**", "data"), ("*.csv", "data"), ("*.csv", "data/*"), ("ds.csv", "."), ("data/khach/*.csv", "data"), ("node_modules/x/**", "node_modules"), ("*.csv", "data/**/*.csv")] {
            assert!(hits(p, Role::Deletes, at, true), "{p}: {at}");
        }
        for (p, at) in [("*.xlsx", "data"), ("*.csv", "node_modules"), ("*.csv", "src"), ("*.csv", "data/*.txt"), ("data/khach/**", "gone"), ("*.md", ".")] {
            assert!(!hits(p, Role::Deletes, at, true), "{p}: {at}");
        }
        assert!(!hits("*.csv", Role::Deletes, "data", false), "a folder that is not empty stays");
        assert!(hits(".env", Role::Reads, ".e*", false) && !hits("data/app.log", Role::Writes, "*.log", false) && hits("data/khach", Role::Writes, "da*/khach/x.csv", false));
        // What a loop over `src/**/*.ts` rewrites is not in a folder that is
        // not there; one that is there is found.
        assert!(!hits("KeToan/**", Role::Writes, "src/**/*.rs", false) && !hits(".env", Role::Writes, "src/*", false) && hits("src/a.rs", Role::Writes, "src/**/*.rs", false) && hits("a.rs", Role::Writes, "**/*.rs", false));
        // A formatter reaches files of its kind only.
        let kinds = |p: &str, k: &'static [&'static str]| Target::new(p, "", &home).reaches(&Effect { only: Only::Kinds(k), ..effect(Role::Writes, &top, true) }, &Disk::default()).is_some();
        assert!(kinds("src/**", &["rs"]) && !kinds("*.csv", &["rs"]) && !kinds("data/**", &["rs"]));
        std::fs::remove_dir_all(top).unwrap();
    }
}
