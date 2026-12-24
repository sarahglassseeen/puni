//! `code_search`: ranked search over the project's code, for questions like
//! "where is the retry logic" when the exact name is unknown. Port of the
//! lexical part of aizen's codebase index: files are cut into chunks at
//! symbol starts (fn/struct/class/def/function …, else 80-line windows),
//! identifiers are split (`getUserById` → get, user, by, id), chunks are
//! ranked with BM25 (k1 1.2, b 0.75), plus a bonus when the query names the
//! chunk's symbol or a query word is in the path. Chunks are kept in memory
//! per file and rebuilt only for files whose size or modification time changed.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

const MAX_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 1_000_000;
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
    terms: HashMap<String, u32>,
    len: u32,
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
            let mut terms: HashMap<String, u32> = HashMap::new();
            let toks = tokenize(&body);
            let len = toks.len() as u32;
            for t in toks.into_iter().chain(rel_tokens.iter().cloned()) {
                *terms.entry(t).or_insert(0) += 1;
            }
            let preview = lines[s..e].iter().map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("").chars().take(140).collect();
            Chunk { path: path.to_path_buf(), start: s + 1, end: e, kind, name, preview, terms, len: len.max(1) }
        })
        .collect()
}

type FileKey = (u64, SystemTime);

#[derive(Default)]
struct Index {
    files: HashMap<PathBuf, (FileKey, Vec<Chunk>)>,
}

static INDEXES: Mutex<Option<HashMap<PathBuf, Index>>> = Mutex::new(None);

fn source_files(root: &Path) -> Vec<(PathBuf, FileKey)> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(root).max_depth(25).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        e.depth() == 0 || !(e.file_type().is_dir() && (SKIP_DIRS.contains(&n.as_ref()) || n.starts_with('.')))
    });
    for e in walker.flatten() {
        if out.len() >= MAX_FILES {
            break;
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
    out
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

/// Searches the code under `root` (or `sub` inside it).
pub fn search(root: &Path, sub: Option<&Path>, query: &str, limit: usize) -> Vec<Hit> {
    search_open(root, sub, query, limit, None).0
}

/// [`search`] without the files the owner's rules keep closed, and how many
/// those are.
fn search_open(root: &Path, sub: Option<&Path>, query: &str, limit: usize, closed: Option<&crate::rules::Closed>) -> (Vec<Hit>, usize) {
    let base = sub.unwrap_or(root);
    let mut files = source_files(base);
    let all = files.len();
    // Before anything is counted: how rare a word is tells of them, too.
    files.retain(|(p, _)| !closed.is_some_and(|c| c.holds(p)));
    let held = all - files.len();
    let mut guard = INDEXES.lock().unwrap();
    let all = guard.get_or_insert_with(HashMap::new);
    let index = all.entry(root.to_path_buf()).or_default();
    // Rebuild only what changed.
    for (path, key) in &files {
        let fresh = index.files.get(path).is_some_and(|(k, _)| k == key);
        if !fresh {
            let chunks = std::fs::read(path).ok().and_then(|b| String::from_utf8(b).ok()).map(|t| chunk_file(path.strip_prefix(root).unwrap_or(path), &t)).unwrap_or_default();
            index.files.insert(path.clone(), (*key, chunks));
        }
    }
    let present: std::collections::HashSet<&PathBuf> = files.iter().map(|(p, _)| p).collect();
    if sub.is_none() {
        index.files.retain(|p, _| present.contains(p));
    }
    let chunks: Vec<&Chunk> = index.files.iter().filter(|(p, _)| present.contains(p)).flat_map(|(_, (_, c))| c.iter()).collect();
    let q_tokens: Vec<String> = {
        let mut t = tokenize(query);
        t.sort();
        t.dedup();
        t
    };
    if q_tokens.is_empty() || chunks.is_empty() {
        return (Vec::new(), held);
    }
    let n = chunks.len() as f64;
    let avg = chunks.iter().map(|c| c.len as f64).sum::<f64>() / n;
    let df: HashMap<&str, f64> = q_tokens.iter().map(|t| (t.as_str(), chunks.iter().filter(|c| c.terms.contains_key(t)).count() as f64)).collect();
    let query_lc = query.to_lowercase();
    let (k1, b) = (1.2, 0.75);
    let mut hits: Vec<Hit> = chunks
        .iter()
        .filter_map(|c| {
            let mut score = 0.0;
            for t in &q_tokens {
                let tf = *c.terms.get(t).unwrap_or(&0) as f64;
                if tf == 0.0 {
                    continue;
                }
                let d = df[t.as_str()];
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
    (hits, held)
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

pub fn tool(scope: &crate::state::WorkspaceScope, args: &Value, closed: Option<&crate::rules::Closed>) -> Result<String, String> {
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
    let (hits, held) = search_open(&root, sub.as_deref(), query, limit, closed);
    let held = if held > 0 { format!("\n\n{}", crate::rules::closed::left_out(held)) } else { String::new() };
    if hits.is_empty() {
        return Ok(format!("No code matches '{query}'. Try other words, or grep for exact text.{held}"));
    }
    let mut lines = vec![format!("{} chunk(s) match '{query}' (best first):", hits.len())];
    for h in hits {
        let label = if h.name.is_empty() { String::new() } else { format!("  [{} {}]", h.kind, h.name) };
        lines.push(format!("{}:{}-{}  (score {:.2}){label}", h.path.display().to_string().replace('\\', "/"), h.start, h.end, h.score));
        if h.name.is_empty() {
            lines.push(format!("    {}", h.preview));
        }
    }
    Ok(format!("{}{held}", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let root = std::env::temp_dir().join(format!("punibot-cs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("src")).unwrap();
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
}
