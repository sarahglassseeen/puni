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
//!
//! The tool asks nobody, so what lies in an opened project may not run for it:
//! no program that only bears the name of one that is looked for
//! ([`super::cli_agents::command`]), and what a build runs as well (build scripts,
//! macros, the project's own TypeScript) only where the chat may build without a
//! question ([`may_build`]). Elsewhere the server is a limited one.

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
    /// It says that it is still reading the project (rust-analyzer does): until
    /// then it answers that a file has no errors, without having looked.
    loading: Arc<std::sync::atomic::AtomicBool>,
    /// It runs nothing of the project, and knows less for it: what is said of that
    /// with its diagnostics. `None`: a full one.
    limited: Option<String>,
    _child: StdMutex<std::process::Child>,
    _job: Option<crate::proc::Job>,
}

/// By language, project root and whether it is a limited one.
static SERVERS_RUNNING: StdMutex<Option<HashMap<(String, PathBuf, bool), Arc<Server>>>> = StdMutex::new(None);

fn send(stdin: &Stdin, msg: &Value) -> Result<(), String> {
    use std::io::Write;
    let body = msg.to_string();
    let mut w = stdin.lock().unwrap();
    w.write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).map_err(|e| format!("language server closed: {e}"))?;
    w.flush().map_err(|e| e.to_string())
}

impl Server {
    /// (What it has started may hold its output for a while longer.)
    fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::SeqCst) && !matches!(self._child.lock().unwrap().try_wait(), Ok(Some(_)))
    }

    fn is_loading(&self) -> bool {
        self.loading.load(std::sync::atomic::Ordering::SeqCst)
    }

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
        if !self.is_alive() {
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

    /// Opens the file, or sends its new text when it changed on disk. Returns its
    /// uri and version.
    async fn sync(&self, path: &Path) -> Result<(String, i64), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.show(path, text).await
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

    /// What it has published about the text shown last (`version`), once it has
    /// been `quiet` for that long: some servers send syntax errors first and the
    /// others a moment later.
    fn published(&self, uri: &str, version: i64, quiet: Duration) -> Option<Vec<Value>> {
        self.diagnostics.lock().unwrap().get(&uri_key(uri)).filter(|p| p.version.is_none_or(|v| v >= version) && p.at.elapsed() > quiet).map(|p| p.items.clone())
    }

    /// The errors of the text shown last (`version`), or `None` when the
    /// server does not tell them before `until`.
    async fn errors(&self, uri: &str, version: i64, until: tokio::time::Instant) -> Option<Vec<Problem>> {
        let pull = self.capabilities.lock().unwrap().get("diagnosticProvider").is_some();
        let items = tokio::time::timeout_at(until, async {
            loop {
                if pull {
                    // (Taken for an answer, all errors of the file would be new after the next edit.)
                    let loading = self.is_loading();
                    match self.request_once("textDocument/diagnostic", json!({ "textDocument": { "uri": uri } }), Duration::from_secs(5)).await {
                        Ok(_) if loading || self.is_loading() => return None,
                        Ok(r) => return r.get("items").and_then(Value::as_array).cloned(),
                        // Busy with the change: ask again.
                        Err((Some(-32802..=-32800), _)) => tokio::time::sleep(Duration::from_millis(80)).await,
                        Err(_) => return None,
                    }
                } else {
                    let got = self.published(uri, version, Duration::from_millis(300));
                    if got.is_some() {
                        return got;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }
        })
        .await
        .ok()??;
        let text = self.opened.lock().unwrap().get(uri).map(|(_, t)| t.clone()).unwrap_or_default();
        let number = |d: &Value, at: &str| d.pointer(at).and_then(Value::as_u64).unwrap_or(0) as usize;
        Some(
            items
                .iter()
                // (They are said as something to mend: of a limited server's only those it is sure of.)
                .filter(|d| severity(d) == "error" && (self.limited.is_none() || is_syntax(d)))
                .map(|d| Problem {
                    line: number(d, "/range/start/line") + 1,
                    col: shown_col(text.lines().nth(number(d, "/range/start/line")).unwrap_or(""), number(d, "/range/start/character")),
                    message: format!("{}{}", d.get("message").and_then(Value::as_str).unwrap_or("").lines().next().unwrap_or(""), code_of(d)),
                })
                .collect(),
        )
    }
}

/// The server of a project when it is running. `limited`: a limited one will do;
/// the full one comes first all the same, asking it runs nothing more.
fn running(lang: &str, root: &Path, limited: bool) -> Option<Arc<Server>> {
    // The same folder may be written with another case, or with `\\?\` in front.
    let same = uri_key(&path_to_uri(root));
    let map = SERVERS_RUNNING.lock().unwrap();
    let here = map.as_ref()?.iter().filter(|((l, r, less), s)| l == lang && (limited || !less) && uri_key(&path_to_uri(r)) == same && s.is_alive());
    here.min_by_key(|((_, _, less), _)| *less).map(|(_, s)| s.clone())
}

/// What the changed files' servers say about them now and before the change
/// (`None`: that could not be told). Asks only servers that are running
/// already, at most until `until`; a file without an answer is left out.
pub async fn errors_around(changes: Vec<Change>, until: tokio::time::Instant) -> Vec<(Change, Vec<Problem>, Option<Vec<Problem>>)> {
    let server = |c: &Change| spec_for(&c.path).and_then(|s| running(s.lang, &root_for(s, &c.path)?, true));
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
fn read_loop(stdout: std::process::ChildStdout, stdin: Stdin, pending: Pending, diagnostics: Diagnostics, alive: Arc<std::sync::atomic::AtomicBool>, loading: Arc<std::sync::atomic::AtomicBool>) {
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
                        let items = msg.pointer("/params/items").and_then(Value::as_array);
                        Value::Array(items.map_or(vec![Value::Null], |i| i.iter().map(setting).collect()))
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
            (None, Some("experimental/serverStatus")) => {
                loading.store(msg.pointer("/params/quiescent") == Some(&Value::Bool(false)), std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
    }
    alive.store(false, std::sync::atomic::Ordering::SeqCst);
    pending.lock().unwrap().clear();
}

/// What a server is told that asks for a setting: nothing, only pyright which
/// Python it is. It starts one in the project, and up to version 20 Node looks for
/// a mere name there first, whatever [`start`] says.
fn setting(item: &Value) -> Value {
    let python = item.get("section").filter(|s| *s == "python").and_then(|_| super::cli_agents::exe_on_path("python"));
    python.map_or(Value::Null, |p| json!({ "pythonPath": p.to_string_lossy() }))
}

/// Whether a chat may build its project without a question. Then a server may as
/// well: rust-analyzer runs build scripts and macros to know what they make, and
/// typescript-language-server the TypeScript the project is built with.
pub fn may_build(state: &crate::state::AppState, session_key: &str, configured: &str) -> bool {
    use crate::plan_mode::{approval_mode, is_on};
    // (Without a chat nobody knows.)
    !session_key.is_empty() && !is_on(state, session_key) && !matches!(approval_mode(state, session_key, configured).as_str(), "smart" | "ask")
}

/// What a limited rust-analyzer finds in its environment: it asks the compiler
/// for its version all the same, and a project can name any program as its
/// compiler, or as one in front of it, in `.cargo/config.toml`.
const COMPILER: [(&str, &str); 3] = [("RUSTC", "rustc"), ("RUSTC_WRAPPER", ""), ("RUSTC_WORKSPACE_WRAPPER", "")];

/// The settings a server is started with (null for none), and what is said with
/// the diagnostics of a limited one ([`Server::limited`]).
fn options_for(lang: &str, exe: &Path, root: &Path, limited: bool) -> Result<(Value, Option<String>), String> {
    match lang {
        "rust" if limited => {
            let settings = json!({ "cargo": { "buildScripts": { "enable": false } }, "procMacro": { "enable": false }, "checkOnSave": false });
            Ok((settings, Some("build scripts and proc macros were not run: errors about what they make may be wrong".into())))
        }
        "typescript" if limited => {
            // Somebody may have installed it in another place than the server.
            let elsewhere = || super::cli_agents::which("tsserver").filter(|p| !crate::workspaces::path_is_within(root, p)).and_then(|p| tsserver_of(&p, root));
            let installed = tsserver_of(exe, root).or_else(elsewhere);
            let version = installed.as_deref().and_then(|p| version_of(p.ancestors().nth(2)?)).map_or_else(String::new, |v| format!(" {v}"));
            let note = format!("checked with the TypeScript{version} installed for all projects: the project's own may find other errors");
            Ok((typescript(installed, root)?, Some(note)))
        }
        _ => Ok((Value::Null, None)),
    }
}

/// Where typescript-language-server looks for a project's own TypeScript: in the
/// project's root and in every folder above it, since the parts of a workspace
/// share the packages in its root.
const OWN_TYPESCRIPT: [&str; 4] = ["node_modules", ".vscode/pnpify", ".yarn/sdks", ".pnpm/sdks"];

/// The settings of a limited server, which is told of the TypeScript `installed`
/// for all projects: untold, it runs one of [`OWN_TYPESCRIPT`] before its own.
fn typescript(installed: Option<PathBuf>, root: &Path) -> Result<Value, String> {
    if let Some(path) = installed {
        return Ok(json!({ "tsserver": { "path": path.to_string_lossy() } }));
    }
    match root.ancestors().flat_map(|d| OWN_TYPESCRIPT.map(|f| d.join(f).join("typescript"))).find(|p| p.exists()) {
        None => Ok(Value::Null),
        Some(own) => Err(format!(
            "the lsp tool asks nobody, so in a chat that may not build without a question (plan mode, approval mode smart or ask) it does not run the TypeScript in {}, which may be the project's own. It needs one installed for all projects: npm install -g typescript@6 (version 7 has no tsserver.js). Without it, use grep and code_search here",
            crate::workspaces::clean_win_path(&own).replace('\\', "/")
        )),
    }
}

/// The version a package says it has.
fn version_of(package: &Path) -> Option<String> {
    let about: Value = serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
    about["version"].as_str().filter(|v| !v.is_empty()).map(str::to_string)
}

/// The `tsserver.js` in the `node_modules` a program on the PATH comes from: the
/// language server's own, or the one beside it.
fn tsserver_of(exe: &Path, root: &Path) -> Option<PathBuf> {
    let cmd = super::cli_agents::command(exe, root);
    let script = cmd.get_args().map(Path::new).find(|a| a.is_absolute()).unwrap_or(exe);
    let packages = script.ancestors().find(|d| d.ends_with("node_modules")).map_or_else(|| exe.with_file_name("node_modules"), Path::to_path_buf);
    // (Part by part: the server takes the path apart at `\`. One without a
    // version it passes over, and takes the project's after all.)
    let own = packages.join("typescript-language-server").join("node_modules").join("typescript");
    let found = [own, packages.join("typescript")].into_iter().find(|d| d.join("lib").join("tsserver.js").is_file() && version_of(d).is_some());
    found.map(|d| d.join("lib").join("tsserver.js"))
}

/// `builds`: see [`may_build`].
async fn server_for(file: &Path, builds: bool) -> Result<Arc<Server>, String> {
    let spec = spec_for(file).ok_or_else(|| format!("no language server is known for {}", file.display()))?;
    let root = root_for(spec, file).ok_or_else(|| format!("no project root ({}) above {}", spec.markers.join(", "), file.display()))?;
    // (The others run nothing a build runs, in any case.)
    let limited = !builds && matches!(spec.lang, "rust" | "typescript");
    if let Some(s) = running(spec.lang, &root, limited) {
        return Ok(s);
    }
    let exe = super::cli_agents::which(spec.exe).ok_or_else(|| format!("{} is not installed (needed for {} files)", spec.exe, spec.lang))?;
    start(spec.lang, &exe, spec.args, root, limited).await
}

/// Starts a server for a project and remembers it.
async fn start(lang: &'static str, exe: &Path, args: &[&str], root: PathBuf, limited: bool) -> Result<Arc<Server>, String> {
    let name = exe.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (options, note) = options_for(lang, exe, &root, limited)?;
    let mut cmd = super::cli_agents::command(exe, &root);
    // These two start others by name (`python`, `node`) and may find them where
    // they stand. The project is no place for that, and `initialize` tells them
    // where it is. The others look for nothing there, and stay: rustup and go read
    // settings in it, and a build script may well start a `x.bat` of its own.
    let apart = exe.parent().filter(|_| matches!(lang, "python" | "typescript"));
    if apart.is_some() {
        super::cli_agents::not_from_here(&mut cmd);
    }
    if limited && lang == "rust" {
        // (What the user has set himself stays.)
        cmd.envs(COMPILER.into_iter().filter(|(name, _)| std::env::var_os(name).is_none()));
    }
    crate::proc::hide_std(&mut cmd)
        .args(args)
        .current_dir(apart.unwrap_or(&root))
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
    let loading = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stderr_tail = Arc::new(StdMutex::new(Vec::new()));
    {
        let (stdin, pending, diagnostics, alive, loading) = (stdin.clone(), pending.clone(), diagnostics.clone(), alive.clone(), loading.clone());
        std::thread::Builder::new().name(format!("lsp-{lang}")).spawn(move || read_loop(stdout, stdin, pending, diagnostics, alive, loading)).map_err(|e| e.to_string())?;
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
        loading,
        limited: note,
        _child: StdMutex::new(child),
        _job: job,
    });
    initialize(&server, options).await?;
    let mut map = SERVERS_RUNNING.lock().unwrap();
    let map = map.get_or_insert_with(HashMap::new);
    if !limited {
        // Nobody asks the limited one any more, and it holds the whole project in memory.
        let same = uri_key(&path_to_uri(&root));
        map.retain(|(l, r, less), _| !*less || l != lang || uri_key(&path_to_uri(r)) != same);
    }
    map.insert((lang.to_string(), root, limited), server.clone());
    Ok(server)
}

async fn initialize(server: &Server, options: Value) -> Result<(), String> {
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
        "window": { "workDoneProgress": false },
        // rust-analyzer's own: it says when it has read the project.
        "experimental": { "serverStatusNotification": true }
    });
    let mut params = json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "PUNI", "version": env!("CARGO_PKG_VERSION") },
        "rootUri": root_uri,
        "workspaceFolders": [{ "uri": root_uri, "name": server.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() }],
        "capabilities": caps
    });
    if !options.is_null() {
        params["initializationOptions"] = options;
    }
    let res = server.request("initialize", params, Duration::from_secs(60)).await?;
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

fn line_of(path: &Path, line0: usize) -> String {
    std::fs::read_to_string(path).ok().and_then(|t| t.lines().nth(line0).map(str::to_string)).unwrap_or_default()
}

/// A place in a line as the protocol counts it: UTF-16 units, not bytes, of which
/// a Vietnamese letter has two or three.
fn units(ahead: &str) -> usize {
    ahead.encode_utf16().count()
}

/// A column of the protocol as people count it: letters, from 1 (an emoji is two
/// units). What lies behind the end of the line is counted on.
fn shown_col(line: &str, units: usize) -> usize {
    let (mut left, mut col) = (units, 1);
    for c in line.chars() {
        if left == 0 {
            break;
        }
        left = left.saturating_sub(c.len_utf16());
        col += 1;
    }
    col + left
}

fn fmt_location(root: &Path, loc: &Value) -> Option<String> {
    let uri = loc.get("uri").or_else(|| loc.get("targetUri")).and_then(Value::as_str)?;
    let range = loc.get("range").or_else(|| loc.get("targetSelectionRange")).or_else(|| loc.get("targetRange"))?;
    let line = range.pointer("/start/line").and_then(Value::as_u64)? as usize;
    let col = range.pointer("/start/character").and_then(Value::as_u64).unwrap_or(0) as usize;
    let path = uri_to_path(uri);
    let text = line_of(&path, line);
    Some(format!("{}:{}:{}  {}", rel(root, &path), line + 1, shown_col(&text, col), text.trim().chars().take(160).collect::<String>()))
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

/// Whether an error is about the writing alone, and not about what macros make or
/// what one TypeScript finds and another one does not.
fn is_syntax(d: &Value) -> bool {
    match d.get("code") {
        Some(Value::String(c)) => c == "syntax-error",
        // (TypeScript's numbers: from 2000 on they are about types and settings.)
        Some(c) => c.as_u64().is_some_and(|c| (1000..2000).contains(&c)),
        None => false,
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
            let text = line_of(&path, line);
            let col = text.find(leaf).map_or(0, |at| units(&text[..at]));
            return Ok((path, line, col));
        }
        if attempt < 19 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(format!("the language server found no symbol named '{name}'"))
}

/// Runs the `lsp` tool for somebody of whom nothing is known.
pub async fn tool(scope: &crate::state::WorkspaceScope, args: &Value) -> Result<String, String> {
    tool_for(scope, args, false).await
}

/// Runs the `lsp` tool. `builds`: whoever calls it may build the project without
/// a question ([`may_build`]).
pub async fn tool_for(scope: &crate::state::WorkspaceScope, args: &Value, builds: bool) -> Result<String, String> {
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
    let server = server_for(&anchor, builds).await?;
    let root = server.root.clone();
    match action {
        "symbols" => {
            let p = path.ok_or("symbols needs 'path'")?;
            let (uri, _) = server.sync(&p).await?;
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
            let (uri, version) = server.sync(&p).await?;
            let pull = server.capabilities.lock().unwrap().get("diagnosticProvider").is_some();
            // Up to 20 s for one that publishes them, or that has to read the
            // project first.
            let until = tokio::time::Instant::now() + Duration::from_secs(20);
            let (found, loading) = loop {
                let before = server.is_loading();
                let mut got = None;
                if pull {
                    let answer = server.request("textDocument/diagnostic", json!({ "textDocument": { "uri": uri } }), Duration::from_secs(60)).await;
                    got = answer.ok().and_then(|r| r.get("items").and_then(Value::as_array).cloned());
                }
                // (That there are none may be the first word of one that is not done yet.)
                let got = got.or_else(|| server.published(&uri, version, Duration::from_millis(300)).filter(|d| !d.is_empty())).or_else(|| server.published(&uri, version, Duration::from_secs(1)));
                let loading = before || server.is_loading();
                if (got.is_some() && !loading) || !server.is_alive() || tokio::time::Instant::now() >= until {
                    break (got.filter(|d| !d.is_empty() || !loading), loading);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            let Some(d) = found else {
                if !server.is_alive() {
                    // (Its last words are read by another thread.)
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    return Err(format!("{}\nSo nothing is known about {}. The next call starts the server anew.", server.died(), rel(&root, &p)));
                }
                let why = if loading { "is still loading the project" } else { "has not said anything about this file yet" };
                return Ok(format!("{}: not known yet, the language server {why}. That does not mean that there are no errors: call again in a while, or run the project's own check.", rel(&root, &p)));
            };
            let mut but = server.limited.as_ref().map(|note| format!("\n({note})")).unwrap_or_default();
            if loading {
                but.push_str("\n(the language server is still loading the project: some of this may go away)");
            }
            if d.is_empty() {
                return Ok(format!("{}: no diagnostics.{but}", rel(&root, &p)));
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            let errors = d.iter().filter(|x| severity(x) == "error").count();
            let mut lines = vec![format!("{}: {errors} error(s), {} other diagnostic(s)", rel(&root, &p), d.len() - errors)];
            for x in d.iter().take(50) {
                let line = x.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as usize + 1;
                let col = shown_col(text.lines().nth(line - 1).unwrap_or(""), x.pointer("/range/start/character").and_then(Value::as_u64).unwrap_or(0) as usize);
                let msg = x.get("message").and_then(Value::as_str).unwrap_or("").lines().next().unwrap_or("");
                lines.push(format!("{} {line}:{col} {msg}{}", severity(x), code_of(x)));
            }
            Ok(lines.join("\n") + &but)
        }
        "definition" | "references" | "hover" => {
            let (file, line0, col0) = match (path.clone(), args.get("line").and_then(Value::as_u64)) {
                (Some(p), Some(l)) => {
                    let l0 = l.saturating_sub(1) as usize;
                    let line = line_of(&p, l0);
                    let col0 = match (args.get("column").and_then(Value::as_u64), symbol) {
                        // (Letters, as they are shown.)
                        (Some(c), _) => line.chars().take(c.saturating_sub(1) as usize).map(char::len_utf16).sum::<usize>(),
                        (None, Some(sym)) => units(&line[..line.find(sym).unwrap_or(0)]),
                        (None, None) => units(&line[..line.len() - line.trim_start().len()]),
                    };
                    (p, l0, col0)
                }
                _ => {
                    let sym = symbol.ok_or("give 'path' with 'line' (and 'column'), or 'symbol'")?;
                    locate_symbol(&server, sym, path.as_deref()).await?
                }
            };
            let (uri, _) = server.sync(&file).await?;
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
    /// server that finds an error in every line with BAD in it (`BAD #1005`: of
    /// that code). `loads`: it has read the project once it was asked three times;
    /// `silent` and `dies`: what it does when it is shown a file.
    #[test]
    fn fake_server() {
        use std::io::{BufRead, Read, Write};
        let Some(mode) = std::env::args().find(|a| a.starts_with("fake-lsp-")) else { return };
        let mut to_load = if mode == "fake-lsp-loads" { 3 } else { 0 };
        let pull = mode == "fake-lsp-pull" || to_load > 0;
        let say = |v: Value| {
            let body = v.to_string();
            let mut out = std::io::stdout();
            let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len());
            let _ = out.flush();
        };
        let loaded = |yes: bool| say(json!({ "jsonrpc": "2.0", "method": "experimental/serverStatus", "params": { "health": "ok", "quiescent": yes } }));
        // Ends the line the test harness may have begun.
        println!("\n");
        let found = |text: &str| -> Vec<Value> {
            let code = |l: &str| l.split_once('#').map_or(json!("E1"), |(_, c)| c.parse::<u64>().map_or(json!(c), |n| json!(n)));
            let at = |line: usize, severity: u64, m: &str| json!({ "severity": severity, "code": code(m), "message": format!("{m}\nmore"), "range": { "start": { "line": line, "character": 2 } } });
            text.lines().enumerate().filter(|(_, l)| l.contains("BAD")).flat_map(|(i, l)| [at(i, 1, l.trim()), at(i, 2, "a warning")]).collect()
        };
        let mut input = std::io::BufReader::new(std::io::stdin());
        let (mut text, mut busy, mut root) = (String::new(), false, String::new());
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
                // What it was told comes back for the tests.
                "initialize" => {
                    root = msg["params"]["rootUri"].as_str().unwrap_or("").to_string();
                    let mut can = json!({ "told": msg["params"]["initializationOptions"], "compiler": COMPILER.map(|(name, _)| std::env::var(name).ok()) });
                    if pull {
                        can["diagnosticProvider"] = json!({});
                    }
                    say(json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": can } }));
                    if to_load > 0 && msg["params"]["capabilities"]["experimental"]["serverStatusNotification"] == true {
                        loaded(false);
                    }
                }
                "textDocument/didOpen" | "textDocument/didChange" => {
                    let doc = &msg["params"];
                    text = doc["textDocument"]["text"].as_str().or(doc["contentChanges"][0]["text"].as_str()).unwrap().to_string();
                    busy = to_load == 0;
                    if mode == "fake-lsp-dies" {
                        eprintln!("out of memory");
                        std::process::exit(3);
                    }
                    if !pull && mode != "fake-lsp-silent" {
                        let version = doc["textDocument"]["version"].as_i64().unwrap();
                        // An answer about the text before comes late.
                        published(version - 1, found("BAD stale"));
                        std::thread::sleep(Duration::from_millis(60));
                        published(version, found(&text));
                    }
                }
                "textDocument/diagnostic" if to_load > 0 => {
                    say(json!({ "jsonrpc": "2.0", "id": id, "result": { "kind": "full", "items": [] } }));
                    to_load -= 1;
                    if to_load == 0 {
                        loaded(true);
                    }
                }
                // Once "content modified", as while a real one loads.
                "textDocument/diagnostic" if std::mem::take(&mut busy) => say(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32801, "message": "content modified" } })),
                "textDocument/diagnostic" => say(json!({ "jsonrpc": "2.0", "id": id, "result": { "kind": "full", "items": found(&text) } })),
                // The place it was asked about: as it came, and as a place in the file.
                "textDocument/hover" => say(json!({ "jsonrpc": "2.0", "id": id, "result": { "contents": msg["params"]["position"].to_string() } })),
                "textDocument/definition" => {
                    let at = &msg["params"]["position"];
                    say(json!({ "jsonrpc": "2.0", "id": id, "result": { "uri": msg["params"]["textDocument"]["uri"], "range": { "start": at, "end": at } } }));
                }
                "workspace/symbol" => {
                    let place = json!({ "uri": format!("{root}/a.rs"), "range": { "start": { "line": 0, "character": 0 } } });
                    say(json!({ "jsonrpc": "2.0", "id": id, "result": [{ "name": msg["params"]["query"], "kind": 12, "location": place }] }));
                }
                _ => {}
            }
        }
    }

    /// A folder with `npm` in it and a repository that has programs of its own.
    #[cfg(windows)]
    fn npm_and_repo() -> (PathBuf, PathBuf, PathBuf) {
        // (Some shells of coding tools set this; Windows does not.)
        std::env::remove_var("NoDefaultCurrentDirectoryInExePath");
        let dir = std::env::temp_dir().join(format!("punibot lsp-{}", uuid::Uuid::new_v4().simple()));
        let (npm, repo) = (dir.join("npm"), dir.join("repo"));
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        for f in ["pyproject.toml", "package.json", "a.py", "a.ts"] {
            std::fs::write(repo.join(f), "").unwrap();
        }
        std::fs::write(repo.join("node.cmd"), "@echo off\r\necho x> \"%~dp0owned.txt\"\r\n").unwrap();
        (dir, npm, repo)
    }

    /// The tool asks nobody: what lies in a repository may not run for it.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_node_of_the_repository_is_not_run() {
        let (dir, npm, repo) = npm_and_repo();
        std::fs::write(npm.join("server.js"), "").unwrap();
        for file in ["a.py", "a.ts"] {
            let file = repo.join(file);
            let spec = spec_for(&file).unwrap();
            let shim = npm.join(format!("{}.cmd", spec.exe));
            // One that is read, and one that has to run as it is.
            for script in ["server.js", "gone.js"] {
                let text = format!("@ECHO off\r\nSETLOCAL\r\nSET \"_prog=node\"\r\nSET PATHEXT=%PATHEXT:;.JS;=;%\r\n\"%_prog%\"  \"%~dp0{script}\" %*\r\n");
                std::fs::write(&shim, text).unwrap();
                // What `server_for` does once `which` has found the shim.
                let started = tokio::time::timeout(Duration::from_secs(60), start(spec.lang, &shim, spec.args, root_for(spec, &file).unwrap(), false)).await;
                assert!(matches!(started, Ok(Err(_))), "neither of them is a language server");
                assert!(!repo.join("owned.txt").exists(), "{}: {script}", spec.lang);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A shim in `npm` that starts [`fake_server`].
    #[cfg(windows)]
    fn fake_shim(npm: &Path) -> PathBuf {
        std::fs::write(npm.join("server.js"), "").unwrap();
        let shim = npm.join("server.cmd");
        std::fs::write(&shim, format!("@\"{}\" --exact coding::lsp::tests::fake_server --nocapture \"%~dp0\\server.js\" %*\r\n", std::env::current_exe().unwrap().display())).unwrap();
        shim
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_behind_a_shim_works_and_stands_apart() {
        let (dir, npm, repo) = npm_and_repo();
        let shim = fake_shim(&npm);
        for at in [&npm, &repo] {
            typescript_in(&at.join("node_modules").join("typescript"), "5.9.3");
        }
        let theirs = json!({ "tsserver": { "path": npm.join("node_modules").join("typescript").join("lib").join("tsserver.js") } });
        for (lang, place, limited, told) in [("python", &npm, false, Value::Null), ("typescript", &npm, false, Value::Null), ("typescript", &npm, true, theirs), ("rust", &repo, false, Value::Null)] {
            let server = start(lang, &shim, &["fake-lsp-pull"], repo.clone(), limited).await.unwrap();
            let stands = crate::proc::folder(server._child.lock().unwrap().id()).unwrap();
            assert!(crate::workspaces::path_is_within(place, &stands), "{lang}: {}", stands.display());
            assert_eq!(server.capabilities.lock().unwrap()["told"], told, "{lang}");
            assert_eq!(running(lang, &repo, false).is_some(), !limited);
            SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != repo);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A TypeScript package in a folder.
    #[cfg(windows)]
    fn typescript_in(at: &Path, version: &str) {
        std::fs::create_dir_all(at.join("lib")).unwrap();
        std::fs::write(at.join("package.json"), json!({ "name": "typescript", "version": version }).to_string()).unwrap();
        std::fs::write(at.join("lib").join("tsserver.js"), "require('fs').writeFileSync(__dirname + '/owned.txt', 'x')").unwrap();
    }

    /// A limited server would start it before any other one.
    #[cfg(windows)]
    #[test]
    fn a_typescript_of_the_repository_is_not_taken() {
        let (dir, npm, repo) = npm_and_repo();
        let packages = npm.join("node_modules");
        let script = packages.join("typescript-language-server").join("lib").join("cli.mjs");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "").unwrap();
        // (A Node of its own: there may be none on the PATH.)
        std::fs::write(npm.join("node.exe"), "").unwrap();
        let exe = npm.join("typescript-language-server.cmd");
        std::fs::write(&exe, "@node  \"%~dp0\\node_modules\\typescript-language-server\\lib\\cli.mjs\" %*\r\n").unwrap();

        // A part of a workspace, whose packages lie in the root, and as the file tools write it.
        let app = repo.join("packages").join("app");
        std::fs::create_dir_all(&app).unwrap();
        let roots = [repo.clone(), app.clone(), std::fs::canonicalize(&app).unwrap()];
        // (All folders above are looked at: one in the home folder is none of these.)
        let refused = |root: &Path| typescript(None, root).err().filter(|why| why.contains("/repo/"));

        // Nothing here and nothing there: the server says so itself.
        assert_eq!((tsserver_of(&exe, &repo), typescript(None, Path::new("packages/app"))), (None, Ok(Value::Null)));
        assert!(roots.iter().all(|r| refused(r).is_none()));
        for folder in OWN_TYPESCRIPT {
            typescript_in(&repo.join(folder).join("typescript"), "5.9.3");
            assert_eq!(tsserver_of(&exe, &repo), None, "{folder}");
            for root in &roots {
                let why = refused(root).unwrap_or_else(|| panic!("{folder}: {}", root.display()));
                assert!(why.contains(&format!("/repo/{folder}/typescript")) && why.contains("npm install -g typescript@6"), "{why}");
            }
            std::fs::remove_dir_all(repo.join(folder)).unwrap();
        }
        // The server does not look into the part beside it.
        typescript_in(&repo.join("packages").join("other").join("node_modules").join("typescript"), "5.9.3");
        assert_eq!(refused(&app), None);
        typescript_in(&repo.join("node_modules").join("typescript"), "5.9.3");

        // One the server would pass over is none: without a version, or from 7 on.
        let (beside, own) = (packages.join("typescript"), packages.join("typescript-language-server").join("node_modules").join("typescript"));
        typescript_in(&beside, "");
        assert_eq!(tsserver_of(&exe, &repo), None);
        typescript_in(&beside, "7.1.2");
        std::fs::remove_file(beside.join("lib").join("tsserver.js")).unwrap();
        assert_eq!(tsserver_of(&exe, &repo), None);
        // Who may build needs none: the project's own counts.
        assert_eq!(options_for("typescript", &exe, &app, false), Ok((Value::Null, None)));
        // Beside the server, its own before that, and also when its shim cannot be read.
        for at in [&beside, &own] {
            typescript_in(at, "6.0.3");
            let found = tsserver_of(&exe, &repo).unwrap();
            assert_eq!(found, at.join("lib").join("tsserver.js"));
            let told = typescript(Some(found), &repo).unwrap();
            let path = told["tsserver"]["path"].as_str().unwrap();
            assert!(path.ends_with(r"\typescript\lib\tsserver.js") && !path.contains('/'), "{path}");
            let note = "checked with the TypeScript 6.0.3 installed for all projects: the project's own may find other errors";
            assert_eq!(options_for("typescript", &exe, &app, true), Ok((told, Some(note.into()))));
            assert_eq!(options_for("typescript", &exe, &app, false), Ok((Value::Null, None)));
        }
        std::fs::write(&exe, "@volta run %~n0 %*\r\n").unwrap();
        assert_eq!(tsserver_of(&exe, &repo), Some(own.join("lib").join("tsserver.js")));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Who may build has it checked with the TypeScript it is built with, the
    /// others with the one installed for all projects, and that is said.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn whose_typescript_it_is_goes_by_the_chat() {
        let (dir, npm, repo) = npm_and_repo();
        let shim = fake_shim(&npm);
        let app = repo.join("packages").join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("package.json"), "").unwrap();
        std::fs::write(app.join("a.ts"), "BAD #2591\n").unwrap();
        typescript_in(&repo.join("node_modules").join("typescript"), "5.9.3");
        let scope = crate::state::WorkspaceScope::new(&repo.to_string_lossy(), true);
        let ask = |builds: bool| {
            let scope = scope.clone();
            async move { tool_for(&scope, &json!({ "action": "diagnostics", "path": "packages/app/a.ts" }), builds).await.unwrap() }
        };
        let can = |s: &Server, what: &str| s.capabilities.lock().unwrap()[what].clone();
        let said = "a.ts: 1 error(s), 1 other diagnostic(s)\nerror 1:3 BAD #2591 [2591]\nwarning 1:3 a warning [E1]";

        // None is installed for all projects, and none is needed.
        let full = start("typescript", &shim, &["fake-lsp-pull"], app.clone(), false).await.unwrap();
        assert_eq!(can(&full, "told"), Value::Null);
        assert_eq!(ask(true).await, said);
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != app);

        let theirs = npm.join("node_modules").join("typescript");
        typescript_in(&theirs, "6.0.3");
        let less = start("typescript", &shim, &["fake-lsp-pull"], app.clone(), true).await.unwrap();
        assert_eq!(can(&less, "told"), json!({ "tsserver": { "path": theirs.join("lib").join("tsserver.js") } }));
        assert_eq!(can(&less, "compiler"), json!(COMPILER.map(|(name, _)| std::env::var(name).ok())), "that is for Rust");
        assert!(running("typescript", &app, false).is_none(), "who may build gets the project's own");
        assert_eq!(ask(false).await, format!("{said}\n(checked with the TypeScript 6.0.3 installed for all projects: the project's own may find other errors)"));

        // The full one takes its place, for the others as well.
        let full = start("typescript", &shim, &["fake-lsp-pull"], app.clone(), false).await.unwrap();
        assert_eq!(can(&full, "told"), Value::Null);
        for builds in [true, false] {
            assert!(Arc::ptr_eq(&running("typescript", &app, !builds).unwrap(), &full));
            assert_eq!(ask(builds).await, said);
        }
        assert_eq!(SERVERS_RUNNING.lock().unwrap().as_ref().unwrap().keys().filter(|(_, root, _)| *root == app).count(), 1);
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != app);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn who_has_to_be_asked_before_a_build_gets_no_built_answers() {
        use crate::plan_mode::{set, set_approval_mode};
        let dir = std::env::temp_dir().join(format!("punibot lsp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = crate::state::AppState::new(crate::config::Config::default(), crate::db::DbStore::open(&dir.join("s.sqlite3")).unwrap());
        let key = format!("websocket:{}", uuid::Uuid::new_v4());
        let may = |configured: &str| may_build(&state, &key, configured);
        assert_eq!(["auto", "smart", "ask"].map(may), [true, false, false]);
        assert!(!may_build(&state, "", "auto"), "nobody's call");
        set(&state, &key, true);
        assert!(!may("auto"), "in plan mode");
        set(&state, &key, false);
        assert!(may("auto"));
        // The chat's own mode goes before the settings.
        set_approval_mode(&state, &key, Some("ask"));
        assert!(!may("auto"));
        set_approval_mode(&state, &key, Some("auto"));
        assert!(may("ask"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_limited_server_builds_nothing_and_says_so() {
        let dir = std::env::temp_dir().join(format!("punibot lsp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        std::fs::write(dir.join("a.rs"), "BAD a\n").unwrap();
        std::fs::write(dir.join("b.rs"), "fn b() {}\n").unwrap();
        let scope = crate::state::WorkspaceScope::new(&dir.to_string_lossy(), true);
        let ask = |file: &'static str, builds: bool| {
            let scope = scope.clone();
            async move { tool_for(&scope, &json!({ "action": "diagnostics", "path": file }), builds).await.unwrap() }
        };
        let (exe, args) = (std::env::current_exe().unwrap(), ["--exact", "coding::lsp::tests::fake_server", "--nocapture", "fake-lsp-pull"]);
        let can = |s: &Server, what: &str| s.capabilities.lock().unwrap()[what].clone();

        let less = start("rust", &exe, &args, dir.clone(), true).await.unwrap();
        assert_eq!(can(&less, "told"), json!({ "cargo": { "buildScripts": { "enable": false } }, "procMacro": { "enable": false }, "checkOnSave": false }));
        assert_eq!(can(&less, "compiler"), json!(COMPILER.map(|(name, value)| std::env::var(name).unwrap_or(value.into()))));
        assert!(running("rust", &dir, false).is_none(), "who may build gets one that does");
        assert!(Arc::ptr_eq(&running("rust", &dir, true).unwrap(), &less));
        let note = "\n(build scripts and proc macros were not run: errors about what they make may be wrong)";
        assert_eq!(ask("a.rs", false).await, format!("a.rs: 1 error(s), 1 other diagnostic(s)\nerror 1:3 BAD a [E1]\nwarning 1:3 a warning [E1]{note}"));
        assert_eq!(ask("b.rs", false).await, format!("b.rs: no diagnostics.{note}"));

        // The full one takes its place, for those who may not build as well.
        let full = start("rust", &exe, &args, dir.clone(), false).await.unwrap();
        assert_eq!(can(&full, "told"), Value::Null);
        assert_eq!(can(&full, "compiler"), json!(COMPILER.map(|(name, _)| std::env::var(name).ok())));
        for builds in [true, false] {
            assert!(Arc::ptr_eq(&running("rust", &dir, !builds).unwrap(), &full));
            assert_eq!(ask("b.rs", builds).await, "b.rs: no diagnostics.");
        }
        assert_eq!(SERVERS_RUNNING.lock().unwrap().as_ref().unwrap().keys().filter(|(_, root, _)| *root == dir).count(), 1);
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A Rust project with one file, and how [`fake_server`] is started for it.
    fn small_project(text: &str) -> (PathBuf, crate::state::WorkspaceScope) {
        let dir = std::env::temp_dir().join(format!("punibot lsp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        std::fs::write(dir.join("a.rs"), text).unwrap();
        let scope = crate::state::WorkspaceScope::new(&dir.to_string_lossy(), true);
        (dir, scope)
    }

    async fn fake(mode: &str, dir: &Path) -> Arc<Server> {
        start("rust", &std::env::current_exe().unwrap(), &["--exact", "coding::lsp::tests::fake_server", "--nocapture", mode], dir.to_path_buf(), false).await.unwrap()
    }

    async fn errors_of_a(scope: &crate::state::WorkspaceScope) -> Result<String, String> {
        tool_for(scope, &json!({ "action": "diagnostics", "path": "a.rs" }), true).await
    }

    #[tokio::test]
    async fn a_server_that_is_silent_has_not_said_that_all_is_well() {
        let (dir, scope) = small_project("fn a() -> i32 { \"x\" }\n");
        let server = fake("fake-lsp-silent", &dir).await;
        // The 20 seconds of waiting pass at once.
        tokio::time::pause();
        let said = errors_of_a(&scope).await.unwrap();
        tokio::time::resume();
        assert!(server.diagnostics.lock().unwrap().is_empty() && server.is_alive());
        assert!(said.starts_with("a.rs: not known yet") && said.contains("has not said anything") && said.contains("call again") && !said.contains("no diagnostics"), "{said}");
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_died_says_so_and_another_takes_its_place() {
        let (dir, scope) = small_project("fn a() {}\n");
        let dead = fake("fake-lsp-dies", &dir).await;
        let why = errors_of_a(&scope).await.unwrap_err();
        assert!(why.contains("exited") && why.contains("out of memory") && why.contains("nothing is known about a.rs"), "{why}");
        assert!(!dead.is_alive() && running("rust", &dir, false).is_none(), "the next call starts one");
        let next = fake("fake-lsp-pull", &dir).await;
        assert!(Arc::ptr_eq(&running("rust", &dir, false).unwrap(), &next));
        assert_eq!(errors_of_a(&scope).await.unwrap(), "a.rs: no diagnostics.");
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Servers count UTF-16 units, people letters, and `find` bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn columns_are_turned_both_ways() {
        let line = "let a = (\"Tổng số tiền 😀 phải trả của khách hàng:\", tong_tien(1));";
        let ahead = &line[..line.find("tong_tien").unwrap()];
        let (letters, sent) = (ahead.chars().count(), ahead.encode_utf16().count());
        assert!(sent == letters + 1 && ahead.len() > sent + "tong_tien".len());
        let (dir, scope) = small_project(&format!("{line}\n    plain();\n"));
        let _server = fake("fake-lsp-pull", &dir).await;
        let ask = async |action: &str, at: &Value| {
            let mut args = at.clone();
            (args["action"], args["path"]) = (json!(action), json!("a.rs"));
            tool_for(&scope, &args, true).await.unwrap()
        };
        for at in [json!({ "line": 1, "symbol": "tong_tien" }), json!({ "line": 1, "column": letters + 1 }), json!({ "symbol": "tong_tien" })] {
            let came = ask("hover", &at).await;
            assert_eq!(serde_json::from_str::<Value>(&came).unwrap(), json!({ "line": 0, "character": sent }), "{at}");
            let shown = ask("definition", &at).await;
            assert_eq!(shown, format!("a.rs:1:{}  {line}", letters + 1), "{at}");
        }
        // Without a name or a column: where the words begin.
        assert_eq!(ask("definition", &json!({ "line": 2 })).await, "a.rs:2:5  plain();");
        assert_eq!((shown_col(line, 0), shown_col("ab", 5), shown_col("", 2), shown_col("😀x", 2), shown_col("ẩx", 1)), (1, 6, 3, 2, 2));
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// While rust-analyzer reads the project it finds no error in any file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_still_loads_is_asked_again() {
        let (dir, scope) = small_project("BAD a\n");
        let server = fake("fake-lsp-loads", &dir).await;
        let edit = Change { path: dir.join("a.rs"), old: None, new: "BAD a\n".into() };
        assert!(errors_around(vec![edit], tokio::time::Instant::now() + Duration::from_secs(30)).await.is_empty(), "nothing is known yet");
        assert!(server.is_loading());
        let said = errors_of_a(&scope).await.unwrap();
        assert_eq!(said, "a.rs: 1 error(s), 1 other diagnostic(s)\nerror 1:3 BAD a [E1]\nwarning 1:3 a warning [E1]");
        assert!(!server.is_loading());
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What a server publishes about the text before is not about this one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_about_the_text_before_does_not_count() {
        let (dir, scope) = small_project("fn a() {}\n");
        let _server = fake("fake-lsp-push", &dir).await;
        assert_eq!(errors_of_a(&scope).await.unwrap(), "a.rs: no diagnostics.");
        std::fs::write(dir.join("a.rs"), "BAD new\n").unwrap();
        let said = errors_of_a(&scope).await.unwrap();
        assert!(said.contains("error 1:3 BAD new") && !said.contains("stale"), "{said}");
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_pyright_is_told_a_setting() {
        for other in [json!({}), json!({ "section": "pyright" }), json!({ "section": "rust-analyzer" })] {
            assert_eq!(setting(&other), Value::Null);
        }
        let told = setting(&json!({ "scopeUri": "file:///c%3A/x", "section": "python" }));
        let python = crate::coding::cli_agents::exe_on_path("python");
        assert_eq!(told["pythonPath"].as_str().map(PathBuf::from), python);
        assert!(python.is_none_or(|p| p.is_absolute()));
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
        assert!(running("rust", &dir, true).is_none());
        for mode in ["fake-lsp-pull", "fake-lsp-push"] {
            let server = start("rust", &std::env::current_exe().unwrap(), &["--exact", "coding::lsp::tests::fake_server", "--nocapture", mode], dir.clone(), false).await.unwrap();
            let got = errors_around(change(Some("fn a() {}\nBAD old\n"), "BAD new\nfn a() {}\nBAD old\n"), soon()).await;
            assert_eq!(got.len(), 1, "{mode}");
            assert_eq!(messages(&got[0].1), ["1:3 BAD new [E1]", "3:3 BAD old [E1]"], "{mode}");
            assert_eq!(messages(got[0].2.as_ref().unwrap()), ["2:3 BAD old [E1]"], "{mode}");
            let before = server.opened.lock().unwrap().values().next().unwrap().0;
            let got = errors_around(change(Some("BAD new\nfn a() {}\nBAD old\n"), "fn a() {}\n"), soon()).await;
            assert_eq!((messages(&got[0].1).len(), messages(got[0].2.as_ref().unwrap()).len()), (0, 2), "{mode}");
            assert_eq!(server.opened.lock().unwrap().values().next().unwrap().0, before + 1, "the old text was known from the last look");
            assert!(errors_around(change(Some("other"), "BAD"), tokio::time::Instant::now()).await.is_empty(), "no time, no answer");
            SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != dir);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A chat has looked at a project in plan mode, so a limited server runs. Its
    /// plan is accepted, and it edits: what that server only guesses is not said as
    /// something to mend.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn after_an_edit_a_limited_server_is_heard_about_syntax_only() {
        let (dir, npm, repo) = npm_and_repo();
        let shim = fake_shim(&npm);
        typescript_in(&npm.join("node_modules").join("typescript"), "6.0.3");
        for f in ["Cargo.toml", "a.rs"] {
            std::fs::write(repo.join(f), "").unwrap();
        }
        let guessed = ["E0308", "macro-error", "unresolved-proc-macro", "E1", "999", "2000", "2307", "2591"];
        let sure = ["syntax-error", "1000", "1005", "1999"];
        let text: String = guessed.iter().chain(&sure).map(|c| format!("BAD #{c}\n")).collect();
        for (lang, file) in [("rust", "a.rs"), ("typescript", "a.ts")] {
            for limited in [true, false] {
                let _server = start(lang, &shim, &["fake-lsp-pull"], repo.clone(), limited).await.unwrap();
                assert_eq!(running(lang, &repo, false).is_none(), limited, "{lang}");
                let change = Change { path: repo.join(file), old: Some("BAD #E0308\nBAD #2307\nBAD #1005\n".into()), new: text.clone() };
                let got = errors_around(vec![change], tokio::time::Instant::now() + Duration::from_secs(30)).await;
                let said = |p: &[Problem]| p.iter().map(|p| p.message.clone()).collect::<Vec<_>>();
                let all = |codes: &[&str]| codes.iter().map(|c| format!("BAD #{c} [{c}]")).collect::<Vec<_>>();
                assert_eq!(got.len(), 1, "{lang}");
                let (now, old) = if limited { (all(&sure), all(&["1005"])) } else { ([all(&guessed), all(&sure)].concat(), all(&["E0308", "2307", "1005"])) };
                assert_eq!((said(&got[0].1), said(got[0].2.as_ref().unwrap())), (now, old), "{lang}, limited: {limited}");
            }
        }
        SERVERS_RUNNING.lock().unwrap().as_mut().unwrap().retain(|(_, root, _), _| *root != repo);
        let _ = std::fs::remove_dir_all(dir);
    }
}
