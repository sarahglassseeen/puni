//! A small Language Server Protocol client for the `lsp` tool (go to
//! definition, references, hover, document symbols, workspace symbols,
//! diagnostics), after aizen's LSP tools. Servers found on PATH:
//! rust-analyzer, pyright-langserver, typescript-language-server, gopls,
//! clangd. One server per (language, project root), started on first use,
//! kept running, killed with the app (Job Object). Messages use the standard
//! `Content-Length` framing over stdio; documents are synced by sending
//! their full text when they change on disk.
//!
//! After an edit, [`errors_around`] asks a server that is running anyway what
//! the edit broke.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

use super::after_edit::{Change, Problem};

struct ServerSpec {
    lang: &'static str,
    exe: &'static str,
    args: &'static [&'static str],
    exts: &'static [&'static str],
    markers: &'static [&'static str],
}

const SERVERS: &[ServerSpec] = &[
    ServerSpec { lang: "rust", exe: "rust-analyzer", args: &[], exts: &["rs"], markers: &["Cargo.toml"] },
    ServerSpec { lang: "python", exe: "pyright-langserver", args: &["--stdio"], exts: &["py", "pyi"], markers: &["pyproject.toml", "setup.py", "setup.cfg", "requirements.txt", "pyrightconfig.json"] },
    ServerSpec {
        lang: "typescript",
        exe: "typescript-language-server",
        args: &["--stdio"],
        exts: &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"],
        markers: &["tsconfig.json", "jsconfig.json", "package.json"],
    },
    ServerSpec { lang: "go", exe: "gopls", args: &[], exts: &["go"], markers: &["go.mod"] },
    ServerSpec { lang: "cpp", exe: "clangd", args: &[], exts: &["c", "h", "cc", "cpp", "hpp", "cxx"], markers: &["compile_commands.json", "CMakeLists.txt", ".clangd"] },
];

fn language_id(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "go" => "go",
        "c" | "h" => "c",
        _ => "cpp",
    }
}

fn spec_for(path: &Path) -> Option<&'static ServerSpec> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    SERVERS.iter().find(|s| s.exts.contains(&ext.as_str()))
}

/// The nearest folder at or above the file with one of the spec's markers
/// (never the home folder or a drive root).
fn root_for(spec: &ServerSpec, file: &Path) -> Option<PathBuf> {
    let home = dirs::home_dir();
    let mut dir = file.parent();
    let mut best = None;
    while let Some(d) = dir {
        if d.parent().is_none() || home.as_deref() == Some(d) {
            break;
        }
        if spec.markers.iter().any(|m| d.join(m).exists()) {
            best = Some(d.to_path_buf());
            // Rust workspaces: keep going up to the workspace manifest.
            if spec.lang != "rust" {
                break;
            }
        }
        if d.join(".git").exists() {
            break;
        }
        dir = d.parent();
    }
    best.or_else(|| super::project::git_root(file))
}

/// `file:///C:/x/y.rs` with percent-encoding.
pub fn path_to_uri(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.trim_start_matches("//?/");
    let enc: String = s
        .split('/')
        .map(|seg| {
            seg.chars()
                .map(|c| if c.is_ascii_alphanumeric() || "-._~:".contains(c) { c.to_string() } else { c.to_string().bytes().map(|b| format!("%{b:02X}")).collect() })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/");
    if enc.starts_with('/') {
        format!("file://{enc}")
    } else {
        format!("file:///{enc}")
    }
}

pub fn uri_to_path(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    let decoded = urlencoding::decode(rest).map(|c| c.into_owned()).unwrap_or_else(|_| rest.to_string());
    // "/C:/x" → "C:/x"
    let trimmed = if decoded.len() > 2 && decoded.starts_with('/') && decoded.as_bytes()[2] == b':' { decoded[1..].to_string() } else { decoded };
    PathBuf::from(trimmed)
}

/// Servers spell the same file differently (`file:///c%3A/x` vs
/// `file:///C:/x`): diagnostics are keyed by this normalized form.
pub fn uri_key(uri: &str) -> String {
    let p = uri_to_path(uri).to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        p.to_lowercase()
    } else {
        p
    }
}

type Pending = Arc<StdMutex<HashMap<i64, oneshot::Sender<Value>>>>;
type Stdin = Arc<StdMutex<std::process::ChildStdin>>;
type Diagnostics = Arc<StdMutex<HashMap<String, Published>>>;

/// What a server published for a file, and for which version of it.
#[derive(Debug, Clone)]
struct Published {
    version: Option<i64>,
    items: Vec<Value>,
    at: Instant,
}

/// A running language server. Its pipes are served by plain threads, not
/// Tokio's blocking pool: a server never closes its output, and a pool
/// thread stuck on it would stop the runtime from shutting down.
struct Server {
    root: PathBuf,
    stdin: Stdin,
    pending: Pending,
    next_id: StdMutex<i64>,
    /// uri → (version, text) of opened documents.
    opened: StdMutex<HashMap<String, (i64, String)>>,
    /// normalized uri → latest published diagnostics.
    diagnostics: Diagnostics,
    /// normalized uri → text and errors of the last look after an edit.
    last_look: StdMutex<HashMap<String, (String, Vec<Problem>)>>,
    capabilities: StdMutex<Value>,
    /// Last lines the server wrote to stderr (said when it dies).
    stderr_tail: Arc<StdMutex<Vec<String>>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    _child: StdMutex<std::process::Child>,
    _job: Option<crate::proc::Job>,
}

static SERVERS_RUNNING: StdMutex<Option<HashMap<(String, PathBuf), Arc<Server>>>> = StdMutex::new(None);

fn send(stdin: &Stdin, msg: &Value) -> Result<(), String> {
    use std::io::Write;
    let body = msg.to_string();
    let mut w = stdin.lock().unwrap();
    w.write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).map_err(|e| format!("language server closed: {e}"))?;
    w.flush().map_err(|e| e.to_string())
}

impl Server {
    fn died(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap().join("\n");
        if tail.contains("Unknown binary 'rust-analyzer") {
            return "rust-analyzer is not installed for this Rust toolchain (only rustup's stub is). Install it with: rustup component add rust-analyzer".into();
        }
        if tail.trim().is_empty() {
            "the language server exited".into()
        } else {
            format!("the language server exited:\n{tail}")
        }
    }

    /// A request, asked again while the server answers ContentModified (-32801)
    /// or RequestCancelled (-32800), as rust-analyzer does while it loads.
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match self.request_once(method, params.clone(), deadline.saturating_duration_since(tokio::time::Instant::now()).max(Duration::from_secs(1))).await {
                Err((Some(-32801 | -32800), msg)) => {
                    if tokio::time::Instant::now() + Duration::from_millis(500) >= deadline {
                        return Err(msg);
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err((_, msg)) => return Err(msg),
                Ok(v) => return Ok(v),
            }
        }
    }

    async fn request_once(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, (Option<i64>, String)> {
        if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
            return Err((None, self.died()));
        }
        let id = {
            let mut n = self.next_id.lock().unwrap();
            *n += 1;
            *n
        };
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        send(&self.stdin, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).map_err(|e| (None, e))?;
        let v = match tokio::time::timeout(timeout, rx).await {
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                return Err((None, format!("{method} timed out")));
            }
            Ok(Err(_)) => return Err((None, self.died())),
            Ok(Ok(v)) => v,
        };
        if let Some(e) = v.get("error") {
            return Err((e.get("code").and_then(Value::as_i64), e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()));
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        send(&self.stdin, &json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    /// Opens the file, or sends its new text when it changed on disk.
    async fn sync(&self, path: &Path) -> Result<String, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.show(path, text).await.map(|(uri, _)| uri)
    }

    /// Makes `text` the content of the file for the server. Returns its uri and version.
    async fn show(&self, path: &Path, text: String) -> Result<(String, i64), String> {
        let uri = path_to_uri(path);
        let (action, version) = {
            let mut opened = self.opened.lock().unwrap();
            match opened.get_mut(&uri) {
                Some((v, t)) if *t == text => (None, *v),
                Some((v, t)) => {
                    *v += 1;
                    *t = text.clone();
                    (Some((false, *v)), *v)
                }
                None => {
                    opened.insert(uri.clone(), (1, text.clone()));
                    (Some((true, 1)), 1)
                }
            }
        };
        match action {
            Some((true, _)) => self.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri, "languageId": language_id(path), "version": 1, "text": text } })).await?,
            Some((false, v)) => {
                self.diagnostics.lock().unwrap().remove(&uri_key(&uri));
                self.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri, "version": v }, "contentChanges": [{ "text": text }] })).await?
            }
            None => {}
        }
        Ok((uri, version))
    }

    /// The errors of the text shown last (`version`), or `None` when the
    /// server does not tell them before `until`.
    async fn errors(&self, uri: &str, version: i64, until: tokio::time::Instant) -> Option<Vec<Problem>> {
        let pull = self.capabilities.lock().unwrap().get("diagnosticProvider").is_some();
        let items = tokio::time::timeout_at(until, async {
            loop {
                if pull {
                    match self.request_once("textDocument/diagnostic", json!({ "textDocument": { "uri": uri } }), Duration::from_secs(5)).await {
                        Ok(r) => return r.get("items").and_then(Value::as_array).cloned(),
                        // Busy with the change: ask again.
                        Err((Some(-32802..=-32800), _)) => tokio::time::sleep(Duration::from_millis(80)).await,
                        Err(_) => return None,
                    }
                } else {
                    // Some servers send syntax errors first and the others a moment later.
                    let got = self.diagnostics.lock().unwrap().get(&uri_key(uri)).filter(|p| p.version.is_none_or(|v| v >= version) && p.at.elapsed() > Duration::from_millis(300)).map(|p| p.items.clone());
                    if got.is_some() {
                        return got;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }
        })
        .await
        .ok()??;
        let number = |d: &Value, at: &str| d.pointer(at).and_then(Value::as_u64).unwrap_or(0) as usize + 1;
        Some(
            items
                .iter()
                .filter(|d| severity(d) == "error")
                .map(|d| Problem {
                    line: number(d, "/range/start/line"),
                    col: number(d, "/range/start/character"),
                    message: format!("{}{}", d.get("message").and_then(Value::as_str).unwrap_or("").lines().next().unwrap_or(""), code_of(d)),
                })
                .collect(),
        )
    }
}

/// The server of a project when it is running.
fn running(lang: &str, root: &Path) -> Option<Arc<Server>> {
    // The same folder may be written with another case, or with `\\?\` in front.
    let same = uri_key(&path_to_uri(root));
    let map = SERVERS_RUNNING.lock().unwrap();
    let server = map.as_ref()?.iter().find(|((l, r), _)| l == lang && uri_key(&path_to_uri(r)) == same).map(|(_, s)| s.clone());
    server.filter(|s| s.alive.load(std::sync::atomic::Ordering::SeqCst))
}

/// What the changed files' servers say about them now and before the change
/// (`None`: that could not be told). Asks only servers that are running
/// already, at most until `until`; a file without an answer is left out.
pub async fn errors_around(changes: Vec<Change>, until: tokio::time::Instant) -> Vec<(Change, Vec<Problem>, Option<Vec<Problem>>)> {
    let server = |c: &Change| spec_for(&c.path).and_then(|s| running(s.lang, &root_for(s, &c.path)?));
    let jobs: Vec<(Change, Arc<Server>)> = changes.into_iter().filter_map(|c| server(&c).map(|s| (c, s))).take(4).collect();
    if jobs.is_empty() {
        return Vec::new();
    }
    // All old texts first, then all new ones: files are right or wrong together.
    let now = tokio::time::Instant::now();
    let half = now + until.saturating_duration_since(now).mul_f32(0.45);
    let before = jobs.iter().map(|(c, s)| async move {
        let Some(old) = &c.old else { return Some(Vec::new()) };
        let known = s.last_look.lock().unwrap().get(&uri_key(&path_to_uri(&c.path))).filter(|(t, _)| t == old).map(|(_, p)| p.clone());
        if known.is_some() {
            return known;
        }
        let (uri, version) = s.show(&c.path, old.clone()).await.ok()?;
        s.errors(&uri, version, half).await
    });
    let before = futures_util::future::join_all(before).await;
    let mut shown = Vec::new();
    for (c, s) in &jobs {
        shown.push(s.show(&c.path, c.new.clone()).await.ok());
    }
    let after = jobs.iter().zip(&shown).map(|((_, s), shown)| async move {
        let (uri, version) = shown.as_ref()?;
        s.errors(uri, *version, until).await
    });
    let after = futures_util::future::join_all(after).await;
    let mut out = Vec::new();
    for (((c, s), old), new) in jobs.into_iter().zip(before).zip(after) {
        let mut last = s.last_look.lock().unwrap();
        let key = uri_key(&path_to_uri(&c.path));
        match new {
            Some(new) => {
                last.insert(key, (c.new.clone(), new.clone()));
                drop(last);
                out.push((c, new, old));
            }
            None => {
                last.remove(&key);
            }
        }
    }
    out
}

/// Reads framed messages until the server closes its output.
fn read_loop(stdout: std::process::ChildStdout, stdin: Stdin, pending: Pending, diagnostics: Diagnostics, alive: Arc<std::sync::atomic::AtomicBool>) {
    use std::io::{BufRead, Read};
    let mut r = std::io::BufReader::new(stdout);
    'outer: loop {
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break 'outer,
                Ok(_) => {}
            }
            let l = line.trim();
            if l.is_empty() {
                break;
            }
            if let Some(v) = l.strip_prefix("Content-Length:") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
        let mut buf = vec![0u8; len];
        if r.read_exact(&mut buf).is_err() {
            break;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else { continue };
        match (msg.get("id"), msg.get("method").and_then(Value::as_str)) {
            (Some(id), None) => {
                if let Some(tx) = id.as_i64().and_then(|i| pending.lock().unwrap().remove(&i)) {
                    let _ = tx.send(msg);
                }
            }
            (Some(id), Some(method)) => {
                let result = match method {
                    "workspace/configuration" => {
                        let n = msg.pointer("/params/items").and_then(Value::as_array).map(Vec::len).unwrap_or(1);
                        Value::Array(vec![Value::Null; n])
                    }
                    _ => Value::Null,
                };
                let _ = send(&stdin, &json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            }
            (None, Some("textDocument/publishDiagnostics")) => {
                if let (Some(uri), Some(d)) = (msg.pointer("/params/uri").and_then(Value::as_str), msg.pointer("/params/diagnostics").and_then(Value::as_array)) {
                    let version = msg.pointer("/params/version").and_then(Value::as_i64);
                    diagnostics.lock().unwrap().insert(uri_key(uri), Published { version, items: d.clone(), at: Instant::now() });
                }
            }
            _ => {}
        }
    }
    alive.store(false, std::sync::atomic::Ordering::SeqCst);
    pending.lock().unwrap().clear();
}

async fn server_for(file: &Path) -> Result<Arc<Server>, String> {
    let spec = spec_for(file).ok_or_else(|| format!("no language server is known for {}", file.display()))?;
    let root = root_for(spec, file).ok_or_else(|| format!("no project root ({}) above {}", spec.markers.join(", "), file.display()))?;
    if let Some(s) = running(spec.lang, &root) {
        return Ok(s);
    }
    let exe = super::cli_agents::which(spec.exe).ok_or_else(|| format!("{} is not installed (needed for {} files)", spec.exe, spec.lang))?;
    start(spec.lang, &exe, spec.args, root).await
}

/// Starts a server for a project and remembers it.
async fn start(lang: &'static str, exe: &Path, args: &[&str], root: PathBuf) -> Result<Arc<Server>, String> {
    let name = exe.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut cmd = std::process::Command::new(exe);
    crate::proc::hide_std(&mut cmd)
        .args(args)
        .current_dir(&root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = crate::proc::aside(|| cmd.spawn()).map_err(|e| format!("could not start {name}: {e}"))?;
    let job = crate::proc::Job::assign_std(&child);
    let stdin: Stdin = Arc::new(StdMutex::new(child.stdin.take().ok_or("no stdin")?));
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
    let diagnostics = Arc::new(StdMutex::new(HashMap::new()));
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let stderr_tail = Arc::new(StdMutex::new(Vec::new()));
    {
        let (stdin, pending, diagnostics, alive) = (stdin.clone(), pending.clone(), diagnostics.clone(), alive.clone());
        std::thread::Builder::new().name(format!("lsp-{lang}")).spawn(move || read_loop(stdout, stdin, pending, diagnostics, alive)).map_err(|e| e.to_string())?;
    }
    {
        let tail = stderr_tail.clone();
        let _ = std::thread::Builder::new().name(format!("lsp-{lang}-err")).spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut t = tail.lock().unwrap();
                t.push(line.chars().take(300).collect());
                if t.len() > 15 {
                    t.remove(0);
                }
            }
        });
    }
    let server = Arc::new(Server {
        root: root.clone(),
        stdin,
        pending,
        next_id: StdMutex::new(0),
        opened: StdMutex::new(HashMap::new()),
        diagnostics,
        last_look: StdMutex::new(HashMap::new()),
        capabilities: StdMutex::new(Value::Null),
        stderr_tail,
        alive,
        _child: StdMutex::new(child),
        _job: job,
    });
    initialize(&server).await?;
    SERVERS_RUNNING.lock().unwrap().get_or_insert_with(HashMap::new).insert((lang.to_string(), root), server.clone());
    Ok(server)
}

async fn initialize(server: &Server) -> Result<(), String> {
    let root_uri = path_to_uri(&server.root);
    let caps = json!({
        "textDocument": {
            "synchronization": { "didSave": false },
            "publishDiagnostics": { "relatedInformation": false },
            "definition": { "linkSupport": false },
            "references": {},
            "hover": { "contentFormat": ["plaintext", "markdown"] },
            "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
            "diagnostic": {}
        },
        "workspace": { "symbol": {}, "configuration": true, "workspaceFolders": true },
        "window": { "workDoneProgress": false }
    });
    let res = server
        .request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "clientInfo": { "name": "PUNI", "version": env!("CARGO_PKG_VERSION") },
                "rootUri": root_uri,
                "workspaceFolders": [{ "uri": root_uri, "name": server.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() }],
                "capabilities": caps
            }),
            Duration::from_secs(60),
        )
        .await?;
    *server.capabilities.lock().unwrap() = res.get("capabilities").cloned().unwrap_or(Value::Null);
    server.notify("initialized", json!({})).await
}

// ---------------------------------------------------------------------------
// The tool

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "lsp",
        "description": "Ask the project's language server (rust-analyzer, pyright, typescript-language-server, gopls or clangd, when installed): definition / references / hover of the symbol at path+line+column, or of a symbol by name; symbols of a file; workspace_symbols for a name; diagnostics (compiler errors and warnings) of a file. More precise than grep for code navigation; the first call in a project can take a while (indexing).",
        "parameters": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["definition", "references", "hover", "symbols", "workspace_symbols", "diagnostics"] },
                "path": { "type": "string", "description": "The file, relative to the working folder, or absolute" },
                "line": { "type": "integer", "minimum": 1, "description": "1-based line of the symbol." },
                "column": { "type": "integer", "minimum": 1, "description": "1-based column of the symbol (default: first non-space character of the line)." },
                "symbol": { "type": "string", "description": "Symbol name, instead of line/column (definition, references, hover) or the query for workspace_symbols." }
            },
            "required": ["action"]
        }
    }})
}

/// `p` relative to `root` (servers may spell the drive in another case).
fn rel(root: &Path, p: &Path) -> String {
    let ps = p.to_string_lossy().replace('\\', "/");
    let ps = ps.trim_start_matches("//?/").to_string();
    let rs = root.to_string_lossy().replace('\\', "/");
    let rs = rs.trim_start_matches("//?/").trim_end_matches('/');
    // (The place may lie outside, and then the length of `root` may end inside a letter.)
    if ps.len() > rs.len() && ps.get(..rs.len()).is_some_and(|front| front.eq_ignore_ascii_case(rs)) && ps.as_bytes()[rs.len()] == b'/' {
        ps[rs.len() + 1..].to_string()
    } else {
        ps
    }
}

fn line_text(path: &Path, line0: usize) -> String {
    std::fs::read_to_string(path).ok().and_then(|t| t.lines().nth(line0).map(|l| l.trim().chars().take(160).collect())).unwrap_or_default()
}

fn fmt_location(root: &Path, loc: &Value) -> Option<String> {
    let uri = loc.get("uri").or_else(|| loc.get("targetUri")).and_then(Value::as_str)?;
    let range = loc.get("range").or_else(|| loc.get("targetSelectionRange")).or_else(|| loc.get("targetRange"))?;
    let line = range.pointer("/start/line").and_then(Value::as_u64)? as usize;
    let col = range.pointer("/start/character").and_then(Value::as_u64).unwrap_or(0) as usize;
    let path = uri_to_path(uri);
    Some(format!("{}:{}:{}  {}", rel(root, &path), line + 1, col + 1, line_text(&path, line)))
}

fn symbol_kind(k: u64) -> &'static str {
    match k {
        2 => "module",
        5 => "class",
        6 => "method",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        22 => "enum member",
        23 => "struct",
        26 => "type parameter",
        _ => "symbol",
    }
}

fn flatten_symbols(items: &[Value], depth: usize, out: &mut Vec<String>) {
    for s in items {
        if out.len() >= 200 {
            return;
        }
        let name = s.get("name").and_then(Value::as_str).unwrap_or("");
        let kind = symbol_kind(s.get("kind").and_then(Value::as_u64).unwrap_or(0));
        let line = s.pointer("/selectionRange/start/line").or_else(|| s.pointer("/location/range/start/line")).and_then(Value::as_u64).unwrap_or(0) + 1;
        out.push(format!("{}{kind} {name} :{line}", "  ".repeat(depth)));
        if let Some(children) = s.get("children").and_then(Value::as_array) {
            flatten_symbols(children, depth + 1, out);
        }
    }
}

fn severity(d: &Value) -> &'static str {
    match d.get("severity").and_then(Value::as_u64).unwrap_or(1) {
        1 => "error",
        2 => "warning",
        3 => "info",
        _ => "hint",
    }
}

/// " [E0308]"
fn code_of(d: &Value) -> String {
    d.get("code").map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).map(|c| format!(" [{c}]")).unwrap_or_default()
}

/// Finds a symbol by name: (path, line0, col0).
async fn locate_symbol(server: &Server, name: &str, prefer: Option<&Path>) -> Result<(PathBuf, usize, usize), String> {
    let leaf = name.rsplit([':', '.']).next().unwrap_or(name);
    // Indexing servers answer empty at first: ask again for up to ~40 s.
    for attempt in 0..20 {
        let res = server.request("workspace/symbol", json!({ "query": leaf }), Duration::from_secs(30)).await?;
        let items = res.as_array().cloned().unwrap_or_default();
        let mut exact: Vec<&Value> = items.iter().filter(|s| s.get("name").and_then(Value::as_str).is_some_and(|n| n == leaf || n.starts_with(&format!("{leaf}(")))).collect();
        if let Some(p) = prefer {
            let key = uri_key(&path_to_uri(p));
            exact.sort_by_key(|s| s.pointer("/location/uri").and_then(Value::as_str).map(uri_key) != Some(key.clone()));
        }
        if let Some(s) = exact.first() {
            let uri = s.pointer("/location/uri").and_then(Value::as_str).unwrap_or("");
            let line = s.pointer("/location/range/start/line").and_then(Value::as_u64).unwrap_or(0) as usize;
            let path = uri_to_path(uri);
            // Point at the name on that line.
            let col = std::fs::read_to_string(&path).ok().and_then(|t| t.lines().nth(line).and_then(|l| l.find(leaf))).unwrap_or(0);
            return Ok((path, line, col));
        }
        if attempt < 19 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(format!("the language server found no symbol named '{name}'"))
}

/// Runs the `lsp` tool.
pub async fn tool(scope: &crate::state::WorkspaceScope, args: &Value) -> Result<String, String> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    let path = match args.get("path").and_then(Value::as_str).filter(|p| !p.trim().is_empty()) {
        Some(p) => Some(crate::workspaces::resolve_scoped_path(p, scope).map_err(|(_, m)| m)?),
        None => None,
    };
    let symbol = args.get("symbol").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    // A file decides the server; workspace_symbols without one uses the project's language.
    let anchor = match &path {
        Some(p) => p.clone(),
        None => guess_anchor(Path::new(&scope.project_path)).ok_or("give 'path' (a source file) so the right language server can be chosen")?,
    };
    let server = server_for(&anchor).await?;
    let root = server.root.clone();
    match action {
        "symbols" => {
            let p = path.ok_or("symbols needs 'path'")?;
            let uri = server.sync(&p).await?;
            let res = server.request("textDocument/documentSymbol", json!({ "textDocument": { "uri": uri } }), Duration::from_secs(60)).await?;
            let mut out = Vec::new();
            flatten_symbols(res.as_array().map(Vec::as_slice).unwrap_or(&[]), 0, &mut out);
            Ok(if out.is_empty() { "No symbols.".into() } else { format!("Symbols of {}:\n{}", rel(&root, &p), out.join("\n")) })
        }
        "workspace_symbols" => {
            let q = symbol.ok_or("workspace_symbols needs 'symbol' (the name to look for)")?;
            let res = server.request("workspace/symbol", json!({ "query": q }), Duration::from_secs(60)).await?;
            let items = res.as_array().cloned().unwrap_or_default();
            let lines: Vec<String> = items
                .iter()
                .take(50)
                .filter_map(|s| {
                    let loc = fmt_location(&root, s.get("location")?)?;
                    Some(format!("{} {}  {loc}", symbol_kind(s.get("kind").and_then(Value::as_u64).unwrap_or(0)), s.get("name").and_then(Value::as_str).unwrap_or("")))
                })
                .collect();
            Ok(if lines.is_empty() { format!("No symbols match '{q}' (the server may still be indexing; try again shortly).") } else { lines.join("\n") })
        }
        "diagnostics" => {
            let p = path.ok_or("diagnostics needs 'path'")?;
            let uri = server.sync(&p).await?;
            let pull = server.capabilities.lock().unwrap().get("diagnosticProvider").is_some();
            let mut diags: Option<Vec<Value>> = None;
            if pull {
                if let Ok(r) = server.request("textDocument/diagnostic", json!({ "textDocument": { "uri": uri } }), Duration::from_secs(60)).await {
                    diags = r.get("items").and_then(Value::as_array).cloned();
                }
            }
            if diags.is_none() {
                // Wait for the server to publish them (up to 20 s).
                for _ in 0..40 {
                    if let Some(d) = server.diagnostics.lock().unwrap().get(&uri_key(&uri)).cloned() {
                        diags = Some(d.items);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            let d = diags.unwrap_or_default();
            if d.is_empty() {
                return Ok(format!("{}: no diagnostics.", rel(&root, &p)));
            }
            let errors = d.iter().filter(|x| severity(x) == "error").count();
            let mut lines = vec![format!("{}: {errors} error(s), {} other diagnostic(s)", rel(&root, &p), d.len() - errors)];
            for x in d.iter().take(50) {
                let line = x.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) + 1;
                let col = x.pointer("/range/start/character").and_then(Value::as_u64).unwrap_or(0) + 1;
                let msg = x.get("message").and_then(Value::as_str).unwrap_or("").lines().next().unwrap_or("");
                lines.push(format!("{} {line}:{col} {msg}{}", severity(x), code_of(x)));
            }
            Ok(lines.join("\n"))
        }
        "definition" | "references" | "hover" => {
            let (file, line0, col0) = match (path.clone(), args.get("line").and_then(Value::as_u64)) {
                (Some(p), Some(l)) => {
                    let l0 = l.saturating_sub(1) as usize;
                    let col0 = match args.get("column").and_then(Value::as_u64) {
                        Some(c) => c.saturating_sub(1) as usize,
                        None => {
                            let text = std::fs::read_to_string(&p).unwrap_or_default();
                            let line = text.lines().nth(l0).unwrap_or("");
                            match symbol {
                                Some(sym) => line.find(sym).unwrap_or(0),
                                None => line.len() - line.trim_start().len(),
                            }
                        }
                    };
                    (p, l0, col0)
                }
                _ => {
                    let sym = symbol.ok_or("give 'path' with 'line' (and 'column'), or 'symbol'")?;
                    locate_symbol(&server, sym, path.as_deref()).await?
                }
            };
            let uri = server.sync(&file).await?;
            let pos = json!({ "textDocument": { "uri": uri }, "position": { "line": line0, "character": col0 } });
            match action {
                "definition" => {
                    let res = server.request("textDocument/definition", pos, Duration::from_secs(60)).await?;
                    let locs: Vec<Value> = match res {
                        Value::Array(a) => a,
                        Value::Null => Vec::new(),
                        one => vec![one],
                    };
                    let lines: Vec<String> = locs.iter().filter_map(|l| fmt_location(&root, l)).collect();
                    Ok(if lines.is_empty() { "No definition found.".into() } else { lines.join("\n") })
                }
                "references" => {
                    let mut p = pos;
                    p["context"] = json!({ "includeDeclaration": true });
                    let res = server.request("textDocument/references", p, Duration::from_secs(90)).await?;
                    let locs = res.as_array().cloned().unwrap_or_default();
                    let lines: Vec<String> = locs.iter().take(100).filter_map(|l| fmt_location(&root, l)).collect();
                    Ok(if lines.is_empty() { "No references found.".into() } else { format!("{} reference(s):\n{}", locs.len(), lines.join("\n")) })
                }
                _ => {
                    let res = server.request("textDocument/hover", pos, Duration::from_secs(60)).await?;
                    let contents = res.get("contents").cloned().unwrap_or(Value::Null);
                    let text = match &contents {
                        Value::String(s) => s.clone(),
                        Value::Object(o) => o.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
                        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string).or_else(|| x.get("value").and_then(Value::as_str).map(str::to_string)).unwrap_or_default()).collect::<Vec<_>>().join("\n"),
                        _ => String::new(),
                    };
                    let text: String = text.lines().take(30).collect::<Vec<_>>().join("\n");
                    Ok(if text.trim().is_empty() { "No hover information.".into() } else { text })
                }
            }
        }
        other => Err(format!("unknown action '{other}'")),
    }
}

/// A source file of the project's main language, to choose a server.
fn guess_anchor(project: &Path) -> Option<PathBuf> {
    for k in super::project::detect(project) {
        let ext = match k.lang {
            "rust" => "rs",
            "python" => "py",
            "typescript" | "javascript" => "ts",
            "go" => "go",
            _ => continue,
        };
        let found = walkdir::WalkDir::new(&k.root)
            .max_depth(6)
            .into_iter()
            .filter_entry(|e| !matches!(e.file_name().to_str(), Some("target" | "node_modules" | ".git")))
            .flatten()
            .find(|e| e.path().extension().and_then(|x| x.to_str()) == Some(ext));
        if let Some(f) = found {
            return Some(f.path().to_path_buf());
        }
    }
    None
}

/// Whether any supported language server is installed (to offer the tool).
pub fn any_installed() -> bool {
    static ANY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ANY.get_or_init(|| SERVERS.iter().any(|s| super::cli_agents::which(s.exe).is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_round_trip() {
        let p = Path::new(r"C:\Users\A B\proj\src\main.rs");
        let u = path_to_uri(p);
        assert_eq!(u, "file:///C:/Users/A%20B/proj/src/main.rs");
        assert_eq!(uri_to_path(&u), PathBuf::from("C:/Users/A B/proj/src/main.rs"));
        assert_eq!(uri_to_path("file:///c%3A/x/y.py"), PathBuf::from("c:/x/y.py"));
        assert_eq!(uri_key("file:///c%3A/X/y.py"), uri_key("file:///C:/X/y.py"));
        assert_eq!(rel(Path::new(r"C:\Proj"), Path::new("c:/Proj/src/a.py")), "src/a.py");
        assert_eq!(rel(Path::new(r"C:\Proj"), Path::new("c:/Projx/a.py")), "c:/Projx/a.py");
        assert_eq!(rel(Path::new(r"\\?\C:\Proj"), Path::new("c:/Proj/a.py")), "a.py");
        // Outside the project, where the length of its path ends inside a letter.
        let (root, outside) = (r"C:\code\ab", "C:/code/Dự án/common/src/lib.rs");
        assert!(!outside.is_char_boundary(root.len()));
        assert_eq!(rel(Path::new(root), Path::new(outside)), outside);
        assert_eq!(rel(Path::new(r"C:\Dự án"), Path::new("c:/Dự án/src/lib.rs")), "src/lib.rs");
    }

    /// Not a real test: the next one starts this binary again as a language
    /// server that finds an error in every line with BAD in it.
    #[test]
    fn fake_server() {
        use std::io::{BufRead, Read, Write};
        let Some(mode) = std::env::args().find(|a| a.starts_with("fake-lsp-")) else { return };
        let pull = mode == "fake-lsp-pull";
        let say = |v: Value| {
            let body = v.to_string();
            let mut out = std::io::stdout();
            let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len());
            let _ = out.flush();
        };
        // Ends the line the test harness may have begun.
        println!("\n");
        let found = |text: &str| -> Vec<Value> {
            let at = |line: usize, severity: u64, m: &str| json!({ "severity": severity, "code": "E1", "message": format!("{m}\nmore"), "range": { "start": { "line": line, "character": 2 } } });
            text.lines().enumerate().filter(|(_, l)| l.contains("BAD")).flat_map(|(i, l)| [at(i, 1, l.trim()), at(i, 2, "a warning")]).collect()
        };
        let mut input = std::io::BufReader::new(std::io::stdin());
        let (mut text, mut busy) = (String::new(), false);
        loop {
            let mut len = 0;
            loop {
                let mut line = String::new();
                if input.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if line.trim().is_empty() {
                    break;
                }
                len = line.trim().strip_prefix("Content-Length:").and_then(|v| v.trim().parse().ok()).unwrap_or(len);
            }
            let mut body = vec![0; len];
            input.read_exact(&mut body).unwrap();
            let msg: Value = serde_json::from_slice(&body).unwrap();
            let id = msg["id"].clone();
            let published = |version: i64, items: Vec<Value>| say(json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": { "uri": msg["params"]["textDocument"]["uri"], "version": version, "diagnostics": items } }));
            match msg["method"].as_str().unwrap_or("") {
                "initialize" => say(json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": if pull { json!({ "diagnosticProvider": {} }) } else { json!({}) } } })),
                "textDocument/didOpen" | "textDocument/didChange" => {
                    let doc = &msg["params"];
                    text = doc["textDocument"]["text"].as_str().or(doc["contentChanges"][0]["text"].as_str()).unwrap().to_string();
                    busy = true;
                    if !pull {
                        let version = doc["textDocument"]["version"].as_i64().unwrap();
                        // An answer about the text before comes late.
                        published(version - 1, found("BAD stale"));
                        std::thread::sleep(Duration::from_millis(60));
                        published(version, found(&text));
                    }
                }
                // Once "content modified", as while a real one loads.
                "textDocument/diagnostic" if std::mem::take(&mut busy) => say(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32801, "message": "content modified" } })),
                "textDocument/diagnostic" => say(json!({ "jsonrpc": "2.0", "id": id, "result": { "kind": "full", "items": found(&text) } })),
                _ => {}
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_server_says_what_an_edit_broke() {
        let dir = std::env::temp_dir().join(format!("punibot lsp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        std::fs::write(dir.join("a.rs"), "").unwrap();
        // The way the file tools write a path, with `\\?\` in front.
        let path = std::fs::canonicalize(dir.join("a.rs")).unwrap();
        let change = |old: Option<&str>, new: &str| vec![Change { path: path.clone(), old: old.map(str::to_string), new: new.to_string() }];
        let soon = || tokio::time::Instant::now() + Duration::from_secs(30);
        let messages = |p: &[Problem]| p.iter().map(|p| format!("{}:{} {}", p.line, p.col, p.message)).collect::<Vec<_>>();
        assert!(errors_around(change(None, "BAD"), soon()).await.is_empty(), "none is running, and none is started");
        assert!(running("rust", &dir).is_none());
        for mode in ["fake-lsp-pull", "fake-lsp-push"] {
            let server = start("rust", &std::env::current_exe().unwrap(), &["--exact", "coding::lsp::tests::fake_server", "--nocapture", mode], dir.clone()).await.unwrap();
            let got = errors_around(change(Some("fn a() {}\nBAD old\n"), "BAD new\nfn a() {}\nBAD old\n"), soon()).await;
            assert_eq!(got.len(), 1, "{mode}");
            assert_eq!(messages(&got[0].1), ["1:3 BAD new [E1]", "3:3 BAD old [E1]"], "{mode}");
            assert_eq!(messages(got[0].2.as_ref().unwrap()), ["2:3 BAD old [E1]"], "{mode}");
            let before = server.opened.lock().unwrap().values().next().unwrap().0;
            let got = errors_around(change(Some("BAD new\nfn a() {}\nBAD old\n"), "fn a() {}\n"), soon()).await;
            assert_eq!((messages(&got[0].1).len(), messages(got[0].2.as_ref().unwrap()).len()), (0, 2), "{mode}");
            assert_eq!(server.opened.lock().unwrap().values().next().unwrap().0, before + 1, "the old text was known from the last look");
            assert!(errors_around(change(Some("other"), "BAD"), tokio::time::Instant::now()).await.is_empty(), "no time, no answer");
            SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root), _| *root != dir);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
