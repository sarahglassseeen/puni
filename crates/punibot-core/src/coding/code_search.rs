//! `code_search`: ranked search over the project's code, for questions like
//! "where is the retry logic" when the exact name is unknown. Port of the
//! lexical part of aizen's codebase index: files are cut into chunks at
//! symbol starts (fn/struct/class/def/function …, else 80-line windows),
//! identifiers are split (`getUserById` → get, user, by, id), chunks are
//! ranked with BM25 (k1 1.2, b 0.75), plus a bonus when the query names the
//! chunk's symbol or a query word is in the path. Chunks are kept in memory
//! per file and rebuilt only for files whose size or modification time changed:
//! those of the folder searched last, for a few minutes, and never of more text
//! than [`MAX_TEXT`] (a folder may hold ten projects and their data). Files
//! there is no room for are read for each search, so all of them are searched.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

const MAX_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 1_000_000;
/// Text of all files together whose chunks are kept.
const MAX_TEXT: u64 = if cfg!(test) { 60_000 } else { 30_000_000 };
/// JSON above this is data.
const DATA_BYTES: u64 = 100_000;
/// How long an index stays in memory without a search.
const KEPT: Duration = Duration::from_secs(5 * 60);
const WINDOW: usize = 80;

const SOURCE_EXTS: &[&str] = &[
    "rs", "py", "pyi", "js", "jsx", "mjs", "cjs", "ts", "tsx", "go", "java", "kt", "kts", "scala", "c", "h", "cc", "cpp", "hpp", "cs", "fs", "swift", "m", "rb", "php", "lua", "dart",
    "ex", "exs", "erl", "hs", "ml", "clj", "zig", "nim", "sh", "ps1", "psm1", "sql", "vue", "svelte", "html", "css", "scss", "toml", "yaml", "yml", "json", "md", "proto", "graphql",
];
const SKIP_DIRS: &[&str] = &["target", "node_modules", ".git", "dist", "build", "out", ".next", ".venv", "venv", "__pycache__", "vendor", ".idea", ".vscode", "bin", "obj", "coverage"];
/// Folders without code of the project (or with a name that hides them).
pub(super) fn skipped(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| SKIP_DIRS.contains(&n.to_string_lossy().as_ref()) || n.to_string_lossy().starts_with('.'))
}

/// A file people work on, by its kind: programs, settings, texts.
pub(super) fn is_source(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).is_some_and(|x| SOURCE_EXTS.contains(&x.to_ascii_lowercase().as_str()))
}

/// A file somebody programs in; settings, data, notes and saved web pages are none.
pub(super) fn is_program(path: &Path) -> bool {
    let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
    let other = matches!(ext.as_str(), "md" | "json" | "yaml" | "yml" | "toml" | "html" | "css" | "scss");
    SOURCE_EXTS.contains(&ext.as_str()) && !other || path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("index.html"))
}

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "are", "was", "where", "what", "how", "when", "which", "who", "does", "not", "its", "has", "have", "use", "used", "can",
    "all", "any", "get", "set", "new", "let", "var", "const", "pub", "fn", "def", "self", "return", "true", "false", "none", "null", "mut", "impl",
];

/// Lowercase words of `text`, with identifiers also split into their parts.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if word.is_empty() {
            continue;
        }
        let whole = word.to_lowercase();
        let mut parts: Vec<String> = Vec::new();
        for piece in word.split('_').filter(|p| !p.is_empty()) {
            let chars: Vec<char> = piece.chars().collect();
            let mut cur = String::new();
            for i in 0..chars.len() {
                let c = chars[i];
                let boundary = i > 0
                    && c.is_uppercase()
                    && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit() || (chars[i - 1].is_uppercase() && chars.get(i + 1).is_some_and(|n| n.is_lowercase())));
                if boundary && !cur.is_empty() {
                    parts.push(cur.to_lowercase());
                    cur.clear();
                }
                cur.push(c);
            }
            if !cur.is_empty() {
                parts.push(cur.to_lowercase());
            }
        }
        let keep = |t: &str| t.chars().count() >= 2 && !STOPWORDS.contains(&t);
        if keep(&whole) {
            out.push(whole.clone());
        }
        if parts.len() > 1 {
            out.extend(parts.into_iter().filter(|p| keep(p) && *p != whole));
        }
    }
    out
}

/// `(kind, name)` when a line starts a symbol.
pub(super) fn symbol_at(line: &str) -> Option<(&'static str, String)> {
    let t = line.trim_start();
    if line.len() - t.len() > 8 {
        return None;
    }
    let t = t
        .trim_start_matches("pub(crate) ")
        .trim_start_matches("pub ")
        .trim_start_matches("export default ")
        .trim_start_matches("export ")
        .trim_start_matches("async ")
        .trim_start_matches("public ")
        .trim_start_matches("private ")
        .trim_start_matches("protected ")
        .trim_start_matches("static ")
        .trim_start_matches("abstract ")
        .trim_start_matches("unsafe ");
    const KINDS: &[(&str, &str)] = &[
        ("fn ", "fn"),
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("trait ", "trait"),
        ("impl ", "impl"),
        ("impl<", "impl"),
        ("mod ", "mod"),
        ("macro_rules! ", "macro"),
        ("def ", "def"),
        ("class ", "class"),
        ("function ", "function"),
        ("interface ", "interface"),
        ("type ", "type"),
        ("func ", "func"),
        ("const ", "const"),
        ("module ", "module"),
    ];
    for (prefix, kind) in KINDS {
        if let Some(rest) = t.strip_prefix(prefix) {
            let rest = rest.trim_start_matches(|c: char| c == '<' || c == '(' || c == ' ');
            // `func (r *T) Name(` in Go: skip the receiver.
            let rest = if *kind == "func" && rest.starts_with(|c: char| c.is_alphabetic()) && t.contains(") ") && t.starts_with("func (") {
                t.split_once(") ").map(|(_, r)| r).unwrap_or(rest)
            } else {
                rest
            };
            let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if !name.is_empty() {
                return Some((kind, name));
            }
        }
    }
    if let Some(h) = t.strip_prefix('#').filter(|_| t.starts_with("# ") || t.starts_with("## ")) {
        let name = h.trim_start_matches('#').trim().to_string();
        if !name.is_empty() {
            return Some(("heading", name));
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct Chunk {
    pub path: PathBuf,
    pub start: usize,
    pub end: usize,
    pub kind: &'static str,
    pub name: String,
    pub preview: String,
    /// How often each word ([`word`]) stands in it, by word.
    terms: Box<[(u64, u32)]>,
    len: u32,
}

impl Chunk {
    fn count(&self, word: u64) -> u32 {
        self.terms.binary_search_by_key(&word, |(w, _)| *w).map_or(0, |i| self.terms[i].1)
    }
}

/// A word as a number: the words of a large project written out take several
/// times the memory.
fn word(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Cuts one file into chunks.
pub fn chunk_file(path: &Path, text: &str) -> Vec<Chunk> {
    let lines: Vec<&str> = text.lines().collect();
    let mut starts: Vec<(usize, &'static str, String)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if let Some((k, n)) = symbol_at(l) {
            starts.push((i, k, n));
        }
    }
    let mut spans: Vec<(usize, usize, &'static str, String)> = Vec::new();
    if starts.is_empty() || lines.len() <= 60 {
        let mut s = 0;
        while s < lines.len() {
            let e = (s + WINDOW).min(lines.len());
            let (k, n) = starts.iter().find(|(i, ..)| *i >= s && *i < e).map(|(_, k, n)| (*k, n.clone())).unwrap_or(("lines", String::new()));
            spans.push((s, e, k, n));
            s = e;
        }
    } else {
        if starts[0].0 > 0 {
            spans.push((0, starts[0].0, "preamble", String::new()));
        }
        for (j, (i, k, n)) in starts.iter().enumerate() {
            let end = starts.get(j + 1).map(|s| s.0).unwrap_or(lines.len());
            let mut s = *i;
            while s < end {
                let e = (s + 400).min(end);
                spans.push((s, e, k, n.clone()));
                s = e;
            }
        }
    }
    let rel_tokens = tokenize(&path.to_string_lossy());
    spans
        .into_iter()
        .filter(|(s, e, ..)| e > s)
        .map(|(s, e, kind, name)| {
            let body = lines[s..e].join("\n");
            let mut counts: HashMap<u64, u32> = HashMap::new();
            let toks = tokenize(&body);
            let len = toks.len() as u32;
            for t in toks.iter().chain(&rel_tokens) {
                *counts.entry(word(t)).or_insert(0) += 1;
            }
            let mut terms: Box<[(u64, u32)]> = counts.into_iter().collect();
            terms.sort_unstable();
            let preview = lines[s..e].iter().map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("").chars().take(140).collect();
            Chunk { path: path.to_path_buf(), start: s + 1, end: e, kind, name, preview, terms, len: len.max(1) }
        })
        .collect()
}

type FileKey = (u64, SystemTime);

/// What is known of a file.
struct Indexed {
    key: FileKey,
    /// How many chunks it has, and how many words stand in all of them.
    size: (usize, u64),
    /// `None`: there was no room for them.
    chunks: Option<Vec<Chunk>>,
}

#[derive(Default)]
struct Index {
    files: HashMap<PathBuf, Indexed>,
}

impl Index {
    /// The text of the files whose chunks are kept.
    fn text(&self) -> u64 {
        self.files.values().filter(|f| f.chunks.is_some()).map(|f| f.key.0).sum()
    }
}

/// The index of the folder searched last. Whoever searches takes it out and
/// works without the lock, so nobody waits for another folder.
struct Shelf {
    kept: Option<(PathBuf, Index)>,
    /// Folders that are being searched right now.
    busy: Vec<PathBuf>,
    /// Grows with every search: tells the timer of an older one to do nothing.
    turn: u64,
}

static SHELF: Mutex<Shelf> = Mutex::new(Shelf { kept: None, busy: Vec::new(), turn: 0 });
static PUT_BACK: Condvar = Condvar::new();

fn shelf() -> MutexGuard<'static, Shelf> {
    SHELF.lock().unwrap_or_else(|p| p.into_inner())
}

/// An index somebody works on. It goes back when he is done, also half built.
struct Taken {
    root: PathBuf,
    index: Index,
}

/// The index of `root`; what is kept of another folder goes. Searches of one
/// folder take turns: side by side, each would build it anew. `None`: stopped.
fn take(root: &Path, stop: &dyn Fn() -> bool) -> Option<Taken> {
    loop {
        let mut s = shelf();
        if !s.busy.iter().any(|r| r == root) {
            s.busy.push(root.to_path_buf());
            let index = s.kept.take().filter(|(r, _)| r == root).map(|(_, i)| i).unwrap_or_default();
            return Some(Taken { root: root.to_path_buf(), index });
        }
        drop(PUT_BACK.wait_timeout(s, Duration::from_millis(100)));
        if stop() {
            return None;
        }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        let (root, index) = (std::mem::take(&mut self.root), std::mem::take(&mut self.index));
        let mut s = shelf();
        s.busy.retain(|r| *r != root);
        s.turn += 1;
        let turn = s.turn;
        let old = s.kept.replace((root, index));
        drop(s);
        PUT_BACK.notify_all();
        drop(old);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                tokio::time::sleep(KEPT).await;
                let_go(turn);
            });
        }
    }
}

/// Frees the memory when nobody has searched since search number `turn`.
fn let_go(turn: u64) {
    let mut s = shelf();
    let old = if s.turn == turn { s.kept.take() } else { None };
    drop(s);
    drop(old);
}

/// The files to look at below `root`, and whether there are more than that.
/// `None`: stopped.
fn source_files(root: &Path, stop: &dyn Fn() -> bool) -> Option<(Vec<(PathBuf, FileKey)>, bool)> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(root).max_depth(25).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        e.depth() == 0 || !(e.file_type().is_dir() && (SKIP_DIRS.contains(&n.as_ref()) || n.starts_with('.')))
    });
    for e in walker.flatten() {
        if stop() {
            return None;
        }
        if out.len() >= MAX_FILES {
            return Some((out, true));
        }
        if !e.file_type().is_file() {
            continue;
        }
        let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if !SOURCE_EXTS.contains(&ext.as_str()) || name.ends_with(".min.js") || name.ends_with(".lock") || name == "package-lock.json" {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        out.push((e.path().to_path_buf(), (meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH))));
    }
    Some((out, false))
}

/// Which files get the room there is: programs, then notes and settings, then
/// data; of each kind the small ones (many of them are slow to read again).
fn rank(path: &Path, bytes: u64) -> (u8, u64) {
    let data = bytes > DATA_BYTES && path.extension().is_some_and(|x| x.eq_ignore_ascii_case("json"));
    (if is_program(path) { 0 } else if data { 2 } else { 1 }, bytes)
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub path: PathBuf,
    pub start: usize,
    pub end: usize,
    pub kind: &'static str,
    pub name: String,
    pub preview: String,
    pub score: f64,
}

/// What a search came to.
#[derive(Default)]
struct Found {
    hits: Vec<Hit>,
    /// Files the owner's rules keep closed.
    held: usize,
    /// There are more files than are looked at.
    more: bool,
}

/// Searches the code under `root` (or `sub` inside it).
pub fn search(root: &Path, sub: Option<&Path>, query: &str, limit: usize) -> Vec<Hit> {
    search_open(root, sub, query, limit, None, &|| false).unwrap_or_default().hits
}

/// [`search`] without the files the owner's rules keep closed. `None` when
/// `stop` said so: it is asked before each file.
fn search_open(root: &Path, sub: Option<&Path>, query: &str, limit: usize, closed: Option<&crate::rules::Closed>, stop: &dyn Fn() -> bool) -> Option<Found> {
    let base = sub.unwrap_or(root);
    let (mut files, more) = source_files(base, stop)?;
    let all = files.len();
    // Before anything is counted: how rare a word is tells of them, too.
    files.retain(|(p, _)| !closed.is_some_and(|c| c.holds(p)));
    let held = all - files.len();
    let q_tokens: Vec<String> = {
        let mut t = tokenize(query);
        t.sort();
        t.dedup();
        t
    };
    if q_tokens.is_empty() {
        return Some(Found { held, more, ..Default::default() });
    }
    let words: Vec<u64> = q_tokens.iter().map(|t| word(t)).collect();
    files.sort_by_cached_key(|(p, k)| rank(p, k.0));
    let mut taken = take(root, stop)?;
    let index = &mut taken.index;
    // Rebuild only what changed. (Of the folders beside `sub` nothing is known.)
    let present: HashMap<&PathBuf, FileKey> = files.iter().map(|(p, k)| (p, *k)).collect();
    index.files.retain(|p, f| present.get(p).map_or(sub.is_some_and(|s| !p.starts_with(s)), |k| *k == f.key));
    let mut room = MAX_TEXT.saturating_sub(index.text());
    // Of the files without room: the chunks that hold a word of the query.
    let mut passing: Vec<Chunk> = Vec::new();
    for (path, key) in &files {
        let known = index.files.get(path);
        if known.is_some_and(|f| f.chunks.is_some()) {
            continue;
        }
        if stop() {
            return None;
        }
        let known = known.is_some();
        let rel = path.strip_prefix(root).unwrap_or(path);
        let text = std::fs::read(path).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
        if known && key.0 > room {
            // Cutting it up again takes much longer than this look at it.
            let (low, name) = (text.to_lowercase(), rel.to_string_lossy().to_lowercase());
            if !q_tokens.iter().any(|t| low.contains(t.as_str()) || name.contains(t.as_str())) {
                continue;
            }
        }
        let mut chunks = chunk_file(rel, &text);
        let size = (chunks.len(), chunks.iter().map(|c| c.len as u64).sum::<u64>());
        let kept = key.0 <= room;
        if kept {
            room -= key.0;
        } else {
            for c in &mut chunks {
                c.terms = c.terms.iter().filter(|(w, _)| words.contains(w)).copied().collect();
            }
            passing.extend(chunks.drain(..).filter(|c| !c.terms.is_empty()));
        }
        index.files.insert(path.clone(), Indexed { key: *key, size, chunks: kept.then_some(chunks) });
    }
    let here: Vec<&Indexed> = index.files.iter().filter(|(p, _)| present.contains_key(p)).map(|(_, f)| f).collect();
    let chunks: Vec<&Chunk> = here.iter().flat_map(|f| f.chunks.iter().flatten()).chain(&passing).collect();
    if chunks.is_empty() {
        return Some(Found { held, more, ..Default::default() });
    }
    let n = here.iter().map(|f| f.size.0).sum::<usize>() as f64;
    let avg = here.iter().map(|f| f.size.1).sum::<u64>() as f64 / n;
    // Each word of the query, and in how many chunks it stands.
    let words: Vec<(u64, f64)> = words.into_iter().map(|w| (w, chunks.iter().filter(|c| c.count(w) > 0).count() as f64)).collect();
    let query_lc = query.to_lowercase();
    let (k1, b) = (1.2, 0.75);
    let mut hits: Vec<Hit> = chunks
        .iter()
        .filter_map(|c| {
            let mut score = 0.0;
            for (w, d) in &words {
                let tf = c.count(*w) as f64;
                if tf == 0.0 {
                    continue;
                }
                let idf = (1.0 + (n - d + 0.5) / (d + 0.5)).ln();
                score += idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * c.len as f64 / avg));
            }
            if score <= 0.0 {
                return None;
            }
            if !c.name.is_empty() && c.name.len() > 2 && query_lc.contains(&c.name.to_lowercase()) {
                score += 5.0;
            }
            let path_lc = c.path.to_string_lossy().to_lowercase();
            if q_tokens.iter().any(|t| t.len() > 2 && path_lc.contains(t.as_str())) {
                score += 1.0;
            }
            Some(Hit { path: c.path.clone(), start: c.start, end: c.end, kind: c.kind, name: c.name.clone(), preview: c.preview.clone(), score })
        })
        .collect();
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    hits.truncate(limit.max(1));
    Some(Found { hits, held, more })
}

/// What was not looked at: without it "No code matches" would be untrue.
fn not_searched(more: bool) -> String {
    if !more {
        return String::new();
    }
    format!("\n\n(Not everything was searched: this folder has more than {MAX_FILES} files. With `path`, the folder of one project in it, that one is searched as a whole.)")
}

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "code_search",
        "description": "Find where something is done in the project's code when you know no word that stands there ('user id lookup' finds getUserById); for exact text use grep. Returns the best functions, classes and sections as file:line ranges.",
        "parameters": {
            "type": "object",
            "properties": {
                "query": { "type": "string", "minLength": 1, "description": "Words, or parts of names" },
                "path": { "type": "string", "description": "Only below this folder, relative to the working folder, or absolute" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Results (default 12)" }
            },
            "required": ["query"]
        }
    }})
}

/// `stop`: whether the user has stopped the turn. Nobody waits for the answer
/// then, but the work would go on.
pub fn tool(scope: &crate::state::WorkspaceScope, args: &Value, closed: Option<&crate::rules::Closed>, stop: &dyn Fn() -> bool) -> Result<String, String> {
    let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
    if query.is_empty() {
        return Err("missing 'query'".into());
    }
    let project = PathBuf::from(&scope.project_path);
    let root = super::project::git_root(&project).filter(|r| project.starts_with(r)).unwrap_or(project);
    let sub = match args.get("path").and_then(Value::as_str).filter(|p| !p.trim().is_empty()) {
        Some(p) => Some(PathBuf::from(crate::workspaces::clean_win_path(&crate::workspaces::resolve_scoped_path(p, scope).map_err(|(_, m)| m)?))),
        None => None,
    };
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(12).clamp(1, 50) as usize;
    // The home folder, one around it, or a whole drive: programs and their data
    // by the ten thousand.
    let base = sub.as_deref().unwrap_or(&root);
    if super::project::is_outer(base) || dirs::home_dir().is_some_and(|h| crate::workspaces::path_is_within(base, &h)) {
        return Err(format!("{} is no project. Give `path`, the folder of one project in it (find_files and list_dir show what is there).", base.display()));
    }
    let Some(found) = search_open(&root, sub.as_deref(), query, limit, closed, stop) else { return Err("stopped".into()) };
    let mut behind = not_searched(found.more);
    if found.held > 0 {
        behind.push_str(&format!("\n\n{}", crate::rules::closed::left_out(found.held)));
    }
    if found.hits.is_empty() {
        return Ok(format!("No code matches '{query}'. Try other words, or grep for exact text.{behind}"));
    }
    let mut lines = vec![format!("{} chunk(s) match '{query}' (best first):", found.hits.len())];
    for h in found.hits {
        let label = if h.name.is_empty() { String::new() } else { format!("  [{} {}]", h.kind, h.name) };
        lines.push(format!("{}:{}-{}  (score {:.2}){label}", h.path.display().to_string().replace('\\', "/"), h.start, h.end, h.score));
        if h.name.is_empty() {
            lines.push(format!("    {}", h.preview));
        }
    }
    Ok(format!("{}{behind}", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// One index is kept for all: who looks at it searches alone.
    fn alone() -> MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn folder(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("punibot-cs{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        root
    }

    fn kept() -> Option<(PathBuf, usize, u64)> {
        shelf().kept.as_ref().map(|(r, i)| (r.clone(), i.files.values().filter(|f| f.chunks.is_some()).count(), i.text()))
    }

    #[test]
    fn tokenizer_splits_identifiers() {
        let t = tokenize("getUserById parse_HTTPResponse x2y");
        for w in ["getuserbyid", "user", "by", "id", "parse_httpresponse", "parse", "http", "response", "x2y"] {
            assert!(t.contains(&w.to_string()), "{w} in {t:?}");
        }
        assert!(!t.contains(&"get".to_string()), "stopword dropped");
    }

    #[test]
    fn finds_the_right_function() {
        let _one = alone();
        let root = folder("");
        std::fs::create_dir_all(root.join("target")).unwrap();
        let mut body = String::from("use std::io;\n\n");
        body.push_str("pub fn retry_with_backoff(attempts: u32) -> u32 {\n    // exponential backoff between attempts\n    attempts * 2\n}\n\n");
        for i in 0..40 {
            body.push_str(&format!("fn helper_{i}() -> u32 {{ {i} }}\n"));
        }
        body.push_str("struct UserCache { users: Vec<String> }\n");
        std::fs::write(root.join("src/net.rs"), &body).unwrap();
        std::fs::write(root.join("src/ui.ts"), "export function renderButton(label: string) {\n  return label;\n}\n").unwrap();
        std::fs::write(root.join("target/junk.rs"), "fn retry_with_backoff() {}").unwrap();
        let hits = search(&root, None, "where is the backoff retry logic", 5);
        assert_eq!(hits[0].name, "retry_with_backoff");
        assert!(hits.iter().all(|h| !h.path.starts_with("target")));
        let hits = search(&root, None, "render button", 5);
        assert_eq!(hits[0].name, "renderButton");
        // A changed file is re-read.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(root.join("src/ui.ts"), "export function drawIcon() {}\n").unwrap();
        assert!(search(&root, None, "render button", 5).iter().all(|h| h.name != "renderButton"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A folder with several projects: programs alone are more than there is
    /// room for, and what is looked for stands in the largest file.
    #[test]
    fn what_there_is_no_room_for_is_searched_all_the_same() {
        let _one = alone();
        let root = folder("large");
        for dir in ["copy", "data"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for i in 0..4 {
            std::fs::write(root.join(format!("copy/part{i}.rs")), format!("fn draw_icon_{i}() {{}}\n{}", "// filling words\n".repeat(700))).unwrap();
        }
        let agent = |name: &str| std::fs::write(root.join("src/agent.rs"), format!("{}fn {name}() {{}}\n", "// other words here\n".repeat(2_000))).unwrap();
        agent("verify_gate");
        std::fs::write(root.join("data/animals.json"), "\"zebra\",\n".repeat(5_000)).unwrap();
        let scope = crate::state::WorkspaceScope::new(&root.to_string_lossy(), true);
        let ask = |args: Value| tool(&scope, &args, None, &|| false).unwrap();
        // The second time as well, when nothing but its size is known of it.
        for query in ["where is the verify gate", "zebra", "where is the verify gate"] {
            let out = ask(json!({ "query": query }));
            let place = if query == "zebra" { "data/animals.json:1-" } else { "src/agent.rs:2001-2001" };
            assert!(out.lines().nth(1).is_some_and(|l| l.starts_with(place)) && !out.contains("Not everything"), "{query}: {out}");
            assert!(kept().is_some_and(|(r, n, text)| r == root && n == 4 && text <= MAX_TEXT), "{:?}", kept());
        }
        assert!(ask(json!({ "query": "giraffe" })).starts_with("No code matches 'giraffe'"));
        // A part of it throws nothing out that the whole needs again.
        let before = kept();
        assert!(ask(json!({ "query": "zebra", "path": "data" })).contains("animals.json:1-"));
        assert_eq!(kept(), before);
        // What stands there now counts, and what is gone does not.
        std::thread::sleep(Duration::from_millis(20));
        agent("model_chain");
        assert!(ask(json!({ "query": "verify gate" })).starts_with("No code matches"));
        assert!(ask(json!({ "query": "model chain" })).contains("src/agent.rs:2001-2001"));
        std::fs::remove_dir_all(root.join("copy")).unwrap();
        assert!(ask(json!({ "query": "draw icon" })).starts_with("No code matches"));
        assert!(kept().is_some_and(|(_, n, text)| n == 1 && text <= MAX_TEXT), "{:?}", kept());
        let _ = std::fs::remove_dir_all(&root);
        // Only of a folder with more files than are listed something is left out.
        assert!(not_searched(false).is_empty() && not_searched(true).contains("Not everything was searched"));
    }

    /// The order of the results does not tell what was kept in memory.
    #[test]
    fn a_file_without_room_counts_like_any_other() {
        let _one = alone();
        let root = folder("same");
        std::fs::write(root.join("src/a.rs"), "fn save_note() {}\n".to_string() + &"// save words of a note\n".repeat(900)).unwrap();
        std::fs::write(root.join("src/b.rs"), "fn read_note() {}\n".to_string() + &"// read words of a note, save\n".repeat(1_100)).unwrap();
        std::fs::write(root.join("src/c.rs"), "struct Note;\n".repeat(1_500)).unwrap();
        let ask = |sub: Option<&Path>| search(&root, sub, "save a note", 5).into_iter().map(|h| (h.path, h.start, h.name, h.score)).collect::<Vec<_>>();
        let first = ask(None);
        assert_eq!(kept().unwrap().1, 2, "one of the three has no room");
        // Known by its size only, then counted anew.
        assert_eq!(ask(None), first);
        shelf().kept = None;
        assert_eq!(ask(Some(&root.join("src"))), first);
        assert_eq!(first.len(), 5);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_whole_drive_is_no_project() {
        let ask = |dir: &Path| tool(&crate::state::WorkspaceScope::new(&dir.to_string_lossy(), false), &json!({ "query": "retry logic" }), None, &|| panic!("nothing is to be read"));
        let home = dirs::home_dir().unwrap();
        for dir in [home.as_path(), home.parent().unwrap(), home.ancestors().last().unwrap()] {
            assert!(ask(dir).unwrap_err().contains("is no project"), "{}", dir.display());
        }
    }

    #[test]
    fn one_folder_is_kept_and_only_for_a_while() {
        let _one = alone();
        let (a, b) = (folder("a"), folder("b"));
        std::fs::write(a.join("src/a.rs"), "fn first_one() {}\n").unwrap();
        std::fs::write(b.join("src/b.rs"), "fn second_one() {}\n").unwrap();
        assert_eq!(search(&a, None, "first one", 5).len(), 1);
        assert_eq!(kept().unwrap().0, a);
        let before = shelf().turn;
        assert_eq!(search(&b, None, "second one", 5).len(), 1);
        assert_eq!(kept().unwrap().0, b);
        // Somebody has searched since: it stays.
        let_go(before);
        assert_eq!(kept().unwrap().0, b);
        let now = shelf().turn;
        let_go(now);
        assert_eq!(kept(), None);
        for dir in [a, b] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_search_ends_when_it_is_stopped() {
        let _one = alone();
        let root = folder("stop");
        for i in 0..10 {
            std::fs::write(root.join(format!("src/f{i}.rs")), format!("fn number_{i}() {{}}\n")).unwrap();
        }
        // Not while the files are looked for, but behind the third one it reads.
        let read = AtomicUsize::new(0);
        let stop = || shelf().busy.contains(&root) && read.fetch_add(1, Ordering::SeqCst) == 3;
        assert!(search_open(&root, None, "number", 5, None, &stop).is_none());
        assert_eq!(kept().map(|(r, n, _)| (r, n)), Some((root.clone(), 3)));
        // What was read is of use to the next one.
        assert_eq!(search(&root, None, "number", 50).len(), 10);
        assert!(search_open(&root, None, "number", 5, None, &|| true).is_none(), "nor are files looked for");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nobody_waits_for_another_folder() {
        let _one = alone();
        let (large, small) = (folder("wait"), folder("small"));
        std::fs::write(large.join("src/a.rs"), "fn first_one() {}\n").unwrap();
        std::fs::write(small.join("src/b.rs"), "fn second_one() {}\n").unwrap();
        let (reading, go_on) = (AtomicBool::new(false), AtomicBool::new(false));
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                let hold = || {
                    if shelf().busy.contains(&large) {
                        reading.store(true, Ordering::SeqCst);
                        while !go_on.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                    false
                };
                search_open(&large, None, "first one", 5, None, &hold).unwrap().hits.len()
            });
            while !reading.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            // (Let go of in any case, or the test would never end.)
            let hits = std::panic::catch_unwind(|| search(&small, None, "second one", 5).len());
            // Another one of the same folder waits, and can be stopped (it is asked
            // three times while the files are looked for).
            let asked = AtomicUsize::new(0);
            let same = search_open(&large, None, "first one", 5, None, &|| asked.fetch_add(1, Ordering::SeqCst) >= 3);
            go_on.store(true, Ordering::SeqCst);
            assert_eq!((hits.unwrap(), same.is_none(), first.join().unwrap()), (1, true, 1));
        });
        for dir in [large, small] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
