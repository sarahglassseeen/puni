//! Right after the agent changed a file: does it still parse? What the change
//! broke is said at once, with the tool's result, while the agent still knows
//! what it did.
//!
//! JSON is read here; Python, JavaScript and PowerShell by their own parsers
//! when they are installed (nothing of the project is run); Rust, TypeScript,
//! Go and C/C++ by a language server, but only one that is running for the
//! project anyway. Only problems the old text did not have are said. What is
//! not installed or takes too long is left out without a word.

use serde::de::IgnoredAny;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::lsp;
use crate::state::WorkspaceScope;
use crate::tools::shell_env;
use crate::workspaces::clean_win_path;

/// All checks of one edit together (tests wait longer: they may run beside a
/// build).
const TIME: Duration = Duration::from_millis(if cfg!(test) { 30_000 } else { 2_500 });
/// Of it, the wait for language servers.
const SERVER_TIME: Duration = Duration::from_millis(1_500);
/// Larger files are not looked at.
const MAX_BYTES: u64 = 1_000_000;
/// Lines of the answer.
const MAX_LINES: usize = 12;
/// A program that was not there is looked for again after this.
const AGAIN: Duration = Duration::from_secs(600);

/// A changed file with its text before (`None`: there was none) and now.
#[derive(Debug, Clone)]
pub struct Change {
    pub path: PathBuf,
    pub old: Option<String>,
    pub new: String,
}

/// An error in a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// 1-based; 0 when it is not known.
    pub line: usize,
    pub col: usize,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reader {
    Json,
    Python,
    Node,
    PowerShell,
    Server,
}

fn reader(path: &Path) -> Option<Reader> {
    Some(match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "json" | "ipynb" | "webmanifest" | "geojson" => Reader::Json,
        "py" | "pyi" | "pyw" => Reader::Python,
        "js" | "mjs" | "cjs" => Reader::Node,
        "ps1" | "psm1" | "psd1" => Reader::PowerShell,
        "rs" | "ts" | "tsx" | "mts" | "cts" | "jsx" | "go" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" => Reader::Server,
        _ => return None,
    })
}

fn text_of(path: &Path) -> Option<String> {
    std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= MAX_BYTES)?;
    crate::tools::text_file::decode(&std::fs::read(path).ok()?).ok().map(|(t, _)| t)
}

/// The text of files that are about to change, for [`look`].
pub async fn before(files: Vec<PathBuf>) -> Vec<(PathBuf, Option<String>)> {
    let files: Vec<PathBuf> = files.into_iter().filter(|f| reader(f).is_some()).collect();
    if files.is_empty() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(move || files.into_iter().map(|f| (text_of(&f), f)).map(|(t, f)| (f, t)).collect()).await.unwrap_or_default()
}

/// Looks at files a tool has just changed (`before`: their old texts, `None`
/// for a new file) and says in a few lines what is broken now and was not
/// then. `None` when nothing is, or nothing could be told in time.
pub async fn look(scope: &WorkspaceScope, files: &[PathBuf], before: &[(PathBuf, Option<String>)]) -> Option<String> {
    let until = Instant::now() + TIME;
    let (files, before) = (files.to_vec(), before.to_vec());
    let changes = tokio::task::spawn_blocking(move || changes(&files, before)).await.ok()?;
    let (served, local): (Vec<Change>, Vec<Change>) = changes.into_iter().partition(|c| reader(&c.path) == Some(Reader::Server));
    let local = tokio::task::spawn_blocking(move || read_locally(local, until));
    let (local, served) = tokio::join!(tokio::time::timeout_at((until + Duration::from_millis(200)).into(), local), lsp::errors_around(served, tokio::time::Instant::now() + SERVER_TIME));
    let mut found: Vec<(Change, Vec<Problem>)> = Vec::new();
    for (change, now, old) in local.ok().and_then(Result::ok).unwrap_or_default().into_iter().chain(served) {
        let problems = unheard(&change, now, old);
        if !problems.is_empty() {
            found.push((change, problems));
        }
    }
    said(Path::new(&scope.project_path), &found)
}

fn same_path(a: &Path, b: &Path) -> bool {
    crate::workspaces::path_is_within(a, b) && crate::workspaces::path_is_within(b, a)
}

fn changes(files: &[PathBuf], before: Vec<(PathBuf, Option<String>)>) -> Vec<Change> {
    let mut out: Vec<Change> = Vec::new();
    for f in files.iter().filter(|f| reader(f).is_some()).take(12) {
        if out.iter().any(|c| same_path(&c.path, f)) {
            continue;
        }
        let Some(new) = text_of(f) else { continue };
        let old = match before.iter().find(|(p, t)| t.is_some() && same_path(p, f)) {
            Some((_, t)) => t.clone(),
            // Moved here: its text stood in a file that is gone now.
            None => before.iter().find(|(p, t)| t.is_some() && p.extension() == f.extension() && !p.exists()).and_then(|(_, t)| t.clone()),
        };
        if old.as_deref() != Some(&new) {
            out.push(Change { path: f.clone(), old, new });
        }
    }
    out
}

type Looked = (Change, Vec<Problem>, Option<Vec<Problem>>);

/// The files whose parser is at hand: their problems now and before.
fn read_locally(changes: Vec<Change>, until: Instant) -> Vec<Looked> {
    let (python, others): (Vec<Change>, Vec<Change>) = changes.into_iter().partition(|c| reader(&c.path) == Some(Reader::Python));
    let mut out = read_python(python, until);
    for c in others {
        let read = match reader(&c.path) {
            Some(Reader::Json) => Some(read_json(&c)),
            Some(Reader::Node) => read_node(&c, until),
            Some(Reader::PowerShell) => read_powershell(&c, until),
            _ => None,
        };
        if let Some((now, old)) = read {
            out.push((c, now, Some(old)));
        }
    }
    out
}

/// What was said about a file and is not mended yet. Without this, a second
/// edit that leaves the error in place would look like a cure.
static OPEN: LazyLock<Mutex<HashMap<PathBuf, HashSet<String>>>> = LazyLock::new(Default::default);

/// The problems worth saying: new ones, and those said before that are still there.
fn unheard(change: &Change, now: Vec<Problem>, old: Option<Vec<Problem>>) -> Vec<Problem> {
    let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
    let key = PathBuf::from(clean_win_path(&change.path).to_lowercase());
    let said = open.remove(&key).unwrap_or_default();
    let mut old: Option<Vec<String>> = old.map(|o| o.into_iter().map(|p| p.message).collect());
    let (first, last) = changed_lines(change.old.as_deref().unwrap_or(""), &change.new);
    let out: Vec<Problem> = now
        .into_iter()
        .filter(|p| {
            said.contains(&p.message)
                || match &mut old {
                    Some(list) => list.iter().position(|m| *m == p.message).map(|i| list.swap_remove(i)).is_none(),
                    // Nobody knows what was wrong before: believe those in the changed lines.
                    None => (first..=last).contains(&p.line),
                }
        })
        .collect();
    if !out.is_empty() {
        if open.len() > 300 {
            open.clear();
        }
        open.insert(key, out.iter().map(|p| p.message.clone()).collect());
    }
    out
}

/// First and last changed line of the new text (1-based), with one more on each
/// side: that is where a missing bracket is noticed.
fn changed_lines(old: &str, new: &str) -> (usize, usize) {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let end = a[start..].iter().rev().zip(b[start..].iter().rev()).take_while(|(x, y)| x == y).count();
    (start.max(1), (b.len() - end + 1).max(start + 1))
}

/// The answer: at most [`MAX_LINES`] lines, each problem with its line of code.
fn said(project: &Path, found: &[(Change, Vec<Problem>)]) -> Option<String> {
    let all: Vec<(&Change, &Problem)> = found.iter().flat_map(|(c, ps)| ps.iter().map(move |p| (c, p))).collect();
    if all.is_empty() {
        return None;
    }
    let mut lines = vec!["New errors after this edit; mend them before you go on:".to_string()];
    let project = clean_win_path(&std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf()));
    for (i, (c, p)) in all.iter().enumerate() {
        let full = clean_win_path(&c.path);
        let name = Path::new(&full).strip_prefix(&project).map(|r| r.to_string_lossy().into_owned()).unwrap_or(full).replace('\\', "/");
        let at = match (p.line, p.col) {
            (0, _) => String::new(),
            (l, 0) => format!(":{l}"),
            (l, c) => format!(":{l}:{c}"),
        };
        let code = p.line.checked_sub(1).and_then(|l| c.new.lines().nth(l)).map(str::trim).filter(|l| !l.is_empty());
        let rest = all.len() - i;
        // Room for this one, and for the line about those that follow.
        if lines.len() + 1 + usize::from(code.is_some()) + usize::from(rest > 1) > MAX_LINES {
            lines.push(format!("and {rest} more"));
            break;
        }
        lines.push(format!("{name}{at}: {}", p.message.chars().take(240).collect::<String>()));
        if let Some(code) = code {
            lines.push(format!("    {}", code.chars().take(140).collect::<String>()));
        }
    }
    Some(lines.join("\n"))
}

// -------------------------------------------------------------------- JSON

/// Files that may hold comments and trailing commas although they are called `.json`.
fn may_have_comments(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let folder = path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(folder.as_str(), ".vscode" | ".devcontainer" | ".zed" | ".cursor")
        || ["tsconfig", "jsconfig", "appsettings", ".eslintrc", ".babelrc"].iter().any(|s| name.starts_with(s))
        || matches!(name.as_str(), "devcontainer.json" | "settings.json" | "keybindings.json" | "launchsettings.json" | "turbo.json" | "nx.json" | "biome.json" | "deno.json" | "wrangler.json" | "api-extractor.json" | "tslint.json" | "renovate.json")
}

/// JSON with blanks for comments and trailing commas: every place stays where
/// it was.
fn plain_json(text: &str) -> String {
    let mut c: Vec<char> = text.chars().collect();
    // The last character that is neither blank nor comment.
    let mut last = 0;
    let mut i = 0;
    while i < c.len() {
        match (c[i], c.get(i + 1)) {
            ('"', _) => {
                i += 1;
                while i < c.len() && c[i] != '"' {
                    i += if c[i] == '\\' { 2 } else { 1 };
                }
                last = i.min(c.len() - 1);
            }
            ('/', Some('/')) => {
                while i < c.len() && c[i] != '\n' {
                    c[i] = ' ';
                    i += 1;
                }
            }
            ('/', Some('*')) => {
                let end = (i + 2..c.len()).find(|j| c[*j] == '*' && c.get(j + 1) == Some(&'/')).map_or(c.len(), |j| j + 2);
                c[i..end].iter_mut().filter(|x| **x != '\n').for_each(|x| *x = ' ');
                i = end;
                continue;
            }
            (x, _) if x.is_whitespace() => {}
            (x, _) => {
                if matches!(x, '}' | ']') && c[last] == ',' {
                    c[last] = ' ';
                }
                last = i;
            }
        }
        i += 1;
    }
    c.into_iter().collect()
}

fn json_error(text: &str) -> Option<Problem> {
    let text = text.trim_start_matches('\u{feff}');
    let e = serde_json::from_str::<IgnoredAny>(text).err()?;
    // serde counts bytes; a person and an editor count characters.
    let line = text.lines().nth(e.line().saturating_sub(1)).unwrap_or("");
    let mut end = e.column().min(line.len());
    while !line.is_char_boundary(end) {
        end += 1;
    }
    let message = e.to_string();
    let message = message.rsplit_once(" at line ").map_or(message.as_str(), |(m, _)| m);
    Some(Problem { line: e.line(), col: line[..end].chars().count().max(1), message: format!("no valid JSON: {message}") })
}

fn read_json(c: &Change) -> (Vec<Problem>, Vec<Problem>) {
    // A template ("{{ name }}") is JSON only once it is filled in.
    if c.old.is_none() && (c.new.contains("{{") || c.new.contains("{%")) {
        return (Vec::new(), Vec::new());
    }
    let had_comments = |o: &str| json_error(o).is_some() && json_error(&plain_json(o)).is_none();
    let lenient = may_have_comments(&c.path) || c.old.as_deref().is_some_and(had_comments);
    let error = |t: &str| if lenient { json_error(&plain_json(t)) } else { json_error(t) };
    let mut now = error(&c.new);
    if let Some(p) = now.as_mut().filter(|_| had_comments(&c.new)) {
        p.message.push_str(" (JSON has no comments and no trailing commas)");
    }
    (now.into_iter().collect(), c.old.as_deref().and_then(error).into_iter().collect())
}

// ---------------------------------------------------------------- programs

/// Where a program is, once it was found.
struct Place(Mutex<Option<(Instant, Option<PathBuf>)>>);

static PYTHON: Place = Place(Mutex::new(None));
static NODE: Place = Place(Mutex::new(None));

impl Place {
    fn find(&self, exe: &str) -> Option<PathBuf> {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match g.as_ref() {
            Some((_, Some(p))) if p.is_file() => return Some(p.clone()),
            Some((at, None)) if at.elapsed() < AGAIN => return None,
            _ => {}
        }
        let path = shell_env::current_path();
        let hits: Vec<PathBuf> = path.split(';').map(|d| Path::new(d.trim().trim_matches('"')).join(exe)).filter(|p| p.is_file()).collect();
        // Windows puts a stand-in there that only points at the Store.
        let found = hits.iter().find(|p| !p.to_string_lossy().to_lowercase().contains(r"\windowsapps\")).or(hits.first()).cloned();
        *g = Some((Instant::now(), found.clone()));
        found
    }

    /// It is there but does not do its work (the Store's stand-in).
    fn useless(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), None));
    }
}

/// Runs a parser on `input`: what it printed, or `None` when it did not start
/// or not end in time.
fn run(program: &Path, args: &[&str], input: &str, file: Option<&Path>, until: Instant) -> Option<(String, String)> {
    let mut cmd = Command::new(program);
    crate::proc::hide_std(&mut cmd).args(args).current_dir(std::env::temp_dir()).env_remove("NODE_OPTIONS").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(f) = file {
        cmd.env("PUNI_FILE", clean_win_path(f));
    }
    let mut child = cmd.spawn().ok()?;
    let job = crate::proc::Job::assign_std(&child);
    let (mut stdin, stdout, stderr) = (child.stdin.take()?, child.stdout.take()?, child.stderr.take()?);
    let input = input.to_string();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let collect = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = pipe.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    };
    let (out, err) = (collect(Box::new(stdout)), collect(Box::new(stderr)));
    let ended = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
            _ => break false,
        }
    };
    if !ended {
        if let Some(j) = &job {
            j.terminate();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = writer.join();
    let (out, err) = (out.join().ok()?, err.join().ok()?);
    ended.then_some((out, err))
}

/// Compiles the texts (nothing is executed): for each `[new, old]` the error
/// or null; the old text only when the new one has an error.
const PYTHON_CHECK: &str = r#"
import json, sys
def error(name, text):
    if text is None:
        return None
    try:
        compile(text, name, "exec", dont_inherit=True)
    except SyntaxError as e:
        return [e.lineno or 0, e.offset or 0, type(e).__name__ + ": " + str(e.msg)]
    except Exception:
        pass
    return None
out = []
for name, new, old in json.load(sys.stdin.buffer):
    now = error(name, new)
    out.append([now, error(name, old) if now else None])
print(json.dumps(["%d.%d" % sys.version_info[:2], out]))
"#;

fn read_python(changes: Vec<Change>, until: Instant) -> Vec<Looked> {
    if changes.is_empty() {
        return Vec::new();
    }
    let Some(python) = PYTHON.find("python.exe") else { return Vec::new() };
    let input = Value::Array(changes.iter().map(|c| json!([c.path.file_name().map(|n| n.to_string_lossy()), c.new, c.old])).collect()).to_string();
    // -I -S: neither the project's nor the user's modules are loaded.
    let Some((out, _)) = run(&python, &["-I", "-S", "-W", "ignore", "-c", PYTHON_CHECK], &input, None, until) else { return Vec::new() };
    let Ok((version, rows)) = serde_json::from_str::<(String, Vec<[Option<(usize, usize, String)>; 2]>)>(out.trim()) else {
        PYTHON.useless();
        return Vec::new();
    };
    let problem = |e: Option<(usize, usize, String)>| e.map(|(line, col, m)| Problem { line, col, message: format!("{m} (Python {version})") }).into_iter().collect::<Vec<_>>();
    changes.into_iter().zip(rows).map(|(c, [now, old])| (c, problem(now), Some(problem(old)))).collect()
}

/// `node --check` of a text as CommonJS or as a module.
fn node_error(node: &Path, text: &str, kind: &str, until: Instant) -> Option<Option<Problem>> {
    let (_, err) = run(node, &["--check", &format!("--input-type={kind}"), "-"], text, None, until)?;
    let Some(message) = err.lines().find(|l| l.starts_with("SyntaxError: ")) else { return Some(None) };
    let at = err.lines().position(|l| l.starts_with("[stdin]:"));
    let line = at.and_then(|i| err.lines().nth(i)?.strip_prefix("[stdin]:")?.parse().ok()).unwrap_or(0);
    let col = at.and_then(|i| err.lines().nth(i + 2)).and_then(|l| l.find('^')).map_or(0, |c| c + 1);
    Some(Some(Problem { line, col, message: message.to_string() }))
}

/// The error of a script that is neither CommonJS nor a module: `.js` can be both.
fn script_error(node: &Path, path: &Path, text: &str, until: Instant) -> Option<Option<Problem>> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let module = text.lines().any(|l| l.starts_with("import ") || l.starts_with("import{") || l.starts_with("export "));
    let kinds: &[&str] = match ext.as_str() {
        "mjs" => &["module"],
        "cjs" => &["commonjs"],
        _ if module => &["module", "commonjs"],
        _ => &["commonjs", "module"],
    };
    let mut first = None;
    for kind in kinds {
        match node_error(node, text, kind, until)? {
            None => return Some(None),
            e => first = first.or(e),
        }
    }
    // JSX is compiled before it runs; Node does not know it.
    Some(first.filter(|p| p.message != "SyntaxError: Unexpected token '<'"))
}

fn read_node(c: &Change, until: Instant) -> Option<(Vec<Problem>, Vec<Problem>)> {
    if c.new.lines().take(5).any(|l| l.contains("@flow")) {
        return None;
    }
    let node = NODE.find("node.exe")?;
    let now = script_error(&node, &c.path, &c.new, until)?;
    let old = match (&now, &c.old) {
        (Some(_), Some(old)) => script_error(&node, &c.path, old, until)?,
        _ => None,
    };
    Some((now.into_iter().collect(), old.into_iter().collect()))
}

/// Parses the file as it lies on disk (Windows PowerShell reads one without a
/// byte order mark in the PC's code page, and may stumble over a dash), and the
/// old text from stdin. One line per error: which, line, column, message.
const POWERSHELL_CHECK: &str = r#"
$u = New-Object System.Text.UTF8Encoding $false
[Console]::OutputEncoding = $u
$old = (New-Object IO.StreamReader([Console]::OpenStandardInput(), $u)).ReadToEnd()
$t = $null; $e = $null
[void][System.Management.Automation.Language.Parser]::ParseFile($env:PUNI_FILE, [ref]$t, [ref]$e)
function Show($which, $list) { foreach ($x in $list) { [Console]::Out.WriteLine("$which`t$($x.Extent.StartLineNumber)`t$($x.Extent.StartColumnNumber)`t$($x.Message -replace '\s+', ' ')") } }
if ($e.Count) {
  Show 'new' $e
  $e = $null
  [void][System.Management.Automation.Language.Parser]::ParseInput($old, [ref]$t, [ref]$e)
  Show 'old' $e
}
[Console]::Out.WriteLine('done')
"#;

fn read_powershell(c: &Change, until: Instant) -> Option<(Vec<Problem>, Vec<Problem>)> {
    let pwsh = shell_env::shells().pwsh;
    // Only PowerShell 7 knows its own syntax.
    if pwsh.is_none() && c.new.lines().take(30).any(|l| l.to_lowercase().replace(' ', "").starts_with("#requires-version7")) {
        return None;
    }
    let program = pwsh.unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", POWERSHELL_CHECK];
    let (out, _) = run(&program, &args, c.old.as_deref().unwrap_or(""), Some(&c.path), until)?;
    if !out.trim_end().ends_with("done") {
        return None;
    }
    let of = |which: &str| {
        out.lines()
            .filter_map(|l| {
                let mut f = l.splitn(4, '\t');
                (f.next()? == which).then_some(())?;
                Some(Problem { line: f.next()?.parse().ok()?, col: f.next()?.parse().ok()?, message: f.next()?.trim().to_string() })
            })
            .collect::<Vec<_>>()
    };
    Some((of("new"), of("old")))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf, WorkspaceScope);

    impl Dir {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("punibot sửa-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&d).unwrap();
            let s = WorkspaceScope::new(&d.to_string_lossy(), true);
            Dir(d, s)
        }
        /// Writes the file as a tool would and looks at it.
        async fn edit(&self, name: &str, text: &str) -> Option<String> {
            let path = self.0.join(name);
            let old = before(vec![path.clone()]).await;
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            look(&self.1, &[path], &old).await
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn broken_json_is_said_with_its_place() {
        let d = Dir::new();
        assert_eq!(d.edit("a.json", "{\"tên\": \"trà\", \"n\": [1, 2]}").await, None);
        let t = d.edit("sub/a.json", "{\n  \"tên\": \"trà\" \"n\": 1\n}").await.unwrap();
        assert_eq!(t, "New errors after this edit; mend them before you go on:\nsub/a.json:2:16: no valid JSON: expected `,` or `}`\n    \"tên\": \"trà\" \"n\": 1");
        // Not mended by the next edit: it is said again, not passed over as old.
        assert!(d.edit("sub/a.json", "{\n  \"tên\": \"trà xanh\" \"n\": 1\n}").await.unwrap().contains("sub/a.json:2:"));
        assert_eq!(d.edit("sub/a.json", "{\n  \"tên\": \"trà xanh\", \"n\": 1\n}").await, None);
        // Broken before by somebody else, and in the same way still: no news.
        std::fs::write(d.0.join("b.json"), "{\"a\": }").unwrap();
        assert_eq!(d.edit("b.json", "{\"b\": 1, \"a\": }").await, None);
        assert!(d.edit("b.json", "{\"b\": 1, \"a\": 2").await.unwrap().contains("EOF"), "another error is");
        // What the limits say: not looked at.
        assert_eq!(d.edit("big.json", &"x".repeat(1_100_000)).await, None);
        assert_eq!(d.edit("notes.txt", "{").await, None);
        assert_eq!(look(&d.1, &[d.0.join("gone.json")], &[]).await, None);
    }

    #[tokio::test]
    async fn json_with_comments_is_fine_where_it_is_usual() {
        let d = Dir::new();
        let jsonc = "{\n  // why\n  \"a\": \"//not a comment, }\", /* b */\n  \"b\": [1, 2,],\n}\n";
        for f in ["tsconfig.json", "tsconfig.build.json", ".vscode/launch.json", "web/appsettings.Development.json"] {
            assert_eq!(d.edit(f, jsonc).await, None, "{f}");
        }
        let t = d.edit("package.json", jsonc).await.unwrap();
        assert!(t.contains("package.json:2:") && t.contains("no comments and no trailing commas"), "{t}");
        let t = d.edit("tsconfig.json", "{\n  /* why\n and how */ \"a\": \n}").await.expect("broken all the same");
        assert!(t.contains("tsconfig.json:4:1: no valid JSON: expected value"), "{t}");
        // A file that always had them, and a template.
        std::fs::write(d.0.join("data.json"), jsonc).unwrap();
        assert_eq!(d.edit("data.json", &jsonc.replace("[1, 2,]", "[3,]")).await, None);
        assert_eq!(d.edit("new.json", "{\"name\": {{ name }}}").await, None);
        assert_eq!(d.edit("bom.json", "\u{feff}{}").await, None);
        assert_eq!(plain_json("[\"a\\\\\", \"b\\\",]\", /*x*/ ] // é"), "[\"a\\\\\", \"b\\\",]\"        ]     ");
        for odd in ["", "\"", "\"\\", "/*", "//", "]", ",]", "{\"a\":1,"] {
            plain_json(odd);
        }
    }

    #[tokio::test]
    async fn python_and_javascript_are_read_by_their_own_parsers() {
        let d = Dir::new();
        if PYTHON.find("python.exe").is_some() {
            assert_eq!(d.edit("app.py", "print('chào')\nif True:\n    raise SystemExit(3)\n").await, None, "nothing is run");
            let t = d.edit("app.py", "print('chào'\nx = 1\n").await.unwrap();
            assert!(t.contains("app.py:1:6: SyntaxError: '(' was never closed (Python 3.") && t.contains("    print('chào'"), "{t}");
            assert!(!d.0.join("__pycache__").exists());
            assert_eq!(d.edit("app.py", "print('chào')\nx = '\\d'\n").await, None, "a warning is no error");
            std::fs::write(d.0.join("old.py"), "print 'two'\n").unwrap();
            assert_eq!(d.edit("old.py", "print 'two'\nprint 'three'\n").await, None, "Python 2, and it was before");
        }
        if NODE.find("node.exe").is_some() {
            for (f, t) in [("a.js", "#!/usr/bin/env node\nconst a = require('fs');\nreturn;\n"), ("b.js", "import a from './a.js';\nexport const b = await a;\n"), ("c.mjs", "export default 1;\n"), ("App.js", "export const App = () => <div>hi</div>;\n"), ("f.js", "// @flow\nlet x: number = 1;\n")] {
                assert_eq!(d.edit(f, t).await, None, "{f}");
            }
            let t = d.edit("b.js", "import a from './a.js';\nexport const b = (1 + ;\n").await.unwrap();
            assert!(t.contains("b.js:2:23: SyntaxError: Unexpected token ';'") && t.contains("    export const b = (1 + ;"), "{t}");
            assert!(d.edit("d.cjs", "export default 1;\n").await.is_some(), "no module");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_scripts() {
        let d = Dir::new();
        assert_eq!(d.edit("a.ps1", "function A { 'ok' }\n").await, None);
        let t = d.edit("a.ps1", "function A {\n  if ($x { 'ok' }\n}\n").await.expect("parser not reached in time");
        assert!(t.contains("a.ps1:2:") && t.contains("if ($x { 'ok' }"), "{t}");
    }

    #[test]
    fn only_new_problems_are_worth_saying() {
        let p = |line: usize, m: &str| Problem { line, col: 1, message: m.into() };
        let c = Change { path: PathBuf::from(format!("C:/x/{}.rs", uuid::Uuid::new_v4())), old: Some("a\nb\nc\nd\n".into()), new: "a\nB1\nB2\nc\nd\n".into() };
        assert_eq!(changed_lines("a\nb\nc\nd\n", "a\nB1\nB2\nc\nd\n"), (1, 4));
        assert_eq!(changed_lines("", "x\ny\n"), (1, 3));
        assert_eq!(changed_lines("a\nb\n", "a\n"), (1, 2));
        // Moved by a line: still the old one. Twice now: one of them is new.
        assert_eq!(unheard(&c, vec![p(4, "old"), p(5, "old"), p(2, "new")], Some(vec![p(3, "old")])), [p(5, "old"), p(2, "new")]);
        assert_eq!(unheard(&c, vec![p(5, "new")], Some(vec![p(5, "new")])), [p(5, "new")], "said and still there");
        assert_eq!(unheard(&c, vec![], Some(vec![])), []);
        assert_eq!(unheard(&c, vec![p(5, "new")], Some(vec![p(5, "new")])), [], "it was mended in between");
        // The state before is unknown: what lies in the changed lines counts.
        assert_eq!(unheard(&c, vec![p(5, "far"), p(3, "near")], None), [p(3, "near")]);
    }

    #[test]
    fn the_answer_is_short() {
        let c = Change { path: PathBuf::from("C:/p/a.rs"), old: None, new: "ư".repeat(500) + "\n\nlast\n" };
        let ps: Vec<Problem> = (0..30).map(|i| Problem { line: i % 4, col: 0, message: "ệ".repeat(400) }).collect();
        let t = said(Path::new("C:/p"), &[(c, ps)]).unwrap();
        assert_eq!(t.lines().count(), MAX_LINES, "{t}");
        assert!(t.lines().last().unwrap().starts_with("and ") && t.lines().all(|l| l.chars().count() < 300), "{t}");
        assert_eq!(said(Path::new("C:/p"), &[]), None);
    }
}
