//! `apply_patch`: changes to one or more files in one call. Every edit is tried
//! on a copy first. What fits is written, what does not is reported with its
//! number and the closest text, so that only that edit has to be sent again and
//! not the whole patch. A file is written whole or stays as it was; files that a
//! move ties together are written all or none.
//!
//! Two forms are read: the `edits` list of the schema, and patch text in the
//! envelope GPT models are trained on (`*** Begin Patch`, `*** Update File: …`,
//! `@@`, ` `/`-`/`+` lines) or as a unified diff.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::edit_match::{self, edit_staged, edit_text, Pick};
use super::files::{file_edit, shown, FileCtx};
use super::text_file::{self, Encoding};
use super::file_state::{self, Known};
use super::{err, ok, ToolExecutionResult};
use crate::state::WorkspaceScope;
use crate::workspaces::{native_path, path_is_within, resolve_file};

/// Where a hunk belongs, as far as its `@@` lines say.
#[derive(Debug, Clone, Default, PartialEq)]
struct Spot {
    /// The lines the change comes after, the outer one first (`@@ class B:`,
    /// `@@ def run(self):`).
    anchors: Vec<String>,
    /// From `@@ -12,3 +12,4 @@ fn name` of a diff: the line and how many lines of
    /// the old file it covers. The text behind is only git's guess at the
    /// function around it.
    line: Option<(usize, usize)>,
    heading: String,
    /// `*** End of File`: the old text ends the file.
    at_end: bool,
}

/// The lines of a change before and after it.
type Lines = (Vec<String>, Vec<String>);

#[derive(Debug, Clone, PartialEq)]
struct Hunk {
    spot: Spot,
    lines: Lines,
    /// Read once more, for a patch whose unchanged lines stand as they are in
    /// the file, without the blank that marks them: `        x = 1` has eight.
    unmarked: Option<Lines>,
}

impl Hunk {
    fn texts(&self) -> (String, String) {
        (self.lines.0.join("\n"), self.lines.1.join("\n"))
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Replace { old: String, new: String, all: bool, line: Option<usize> },
    /// Creates the file; one that holds something already is left alone.
    Create(String),
    /// Adds text at the end of the file (or creates it).
    Append(String),
    /// One change of patch text; `first`: a new section for the file begins.
    Hunk { hunk: Hunk, first: bool },
    Delete,
    Move(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Step {
    path: String,
    action: Action,
}

/// An edit that cannot be read, and why.
#[derive(Debug, Clone, PartialEq)]
struct Unread {
    path: String,
    why: String,
}

type Edit = Result<Step, Unread>;

fn field<'a>(v: &'a Value, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|n| v.get(*n).and_then(Value::as_str))
}

// ----------------------------------------------------------------- reading

const PATH: &[&str] = &["path", "file_path", "file", "filename"];

/// `outer`: the path given beside the list, for edits that name none.
fn steps_from_edits(edits: &Value, outer: &str) -> Result<Vec<Edit>, String> {
    let parsed;
    let list = match edits {
        Value::Array(a) => a,
        Value::Object(_) => std::slice::from_ref(edits),
        // Some models send the list as a string.
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => {
                parsed = a;
                &parsed
            }
            _ => return steps_from_text(s),
        },
        _ => return Err("missing 'edits' array".into()),
    };
    let mut out = Vec::new();
    for e in list {
        match e.get("edits") {
            // The edits of one file, grouped under its path.
            Some(own) if own.is_array() => out.extend(steps_from_edits(own, field(e, PATH).unwrap_or(outer))?),
            _ => out.push(read_edit(e, outer)),
        }
    }
    Ok(out)
}

fn read_edit(e: &Value, outer: &str) -> Edit {
    let filled = |names: &[&str]| field(e, names).map(str::trim).filter(|t| !t.is_empty());
    let path = filled(PATH).unwrap_or(outer.trim()).to_string();
    let fail = |why: &str| Err(Unread { path: path.clone(), why: why.to_string() });
    if path.is_empty() {
        return fail("it has no 'path'");
    }
    let old = field(e, &["old_text", "old_string", "old_str", "search", "old"]).unwrap_or("").to_string();
    let new = field(e, &["new_text", "new_string", "new_str", "replace", "new", "content"]).map(str::to_string);
    let to = filled(&["new_path", "to", "move_to", "target"]).map(str::to_string);
    let action = filled(&["action", "type", "op"]).unwrap_or(if to.is_some() { "move" } else if old.is_empty() { "create" } else { "replace" }).to_ascii_lowercase();
    let action = match (action.as_str(), new) {
        ("replace" | "update" | "edit" | "modify" | "add" | "create" | "append", None) => return fail("new_text is missing"),
        ("replace" | "update" | "edit" | "modify", Some(new)) if !old.is_empty() => {
            let all = ["replace_all", "replaceAll", "allow_multiple"].iter().any(|k| e.get(*k).and_then(Value::as_bool) == Some(true));
            let line = e.get("line_hint").and_then(Value::as_u64).filter(|n| *n > 0).map(|n| n as usize);
            Action::Replace { old, new, all, line }
        }
        // Nothing to look for: the text of a new file.
        ("replace" | "update" | "edit" | "modify" | "add" | "create", Some(new)) => Action::Create(new),
        ("append", Some(new)) => Action::Append(new),
        ("delete" | "remove", _) => Action::Delete,
        ("move" | "rename", _) => match to {
            Some(to) => Action::Move(to),
            None => return fail("new_path is missing"),
        },
        (other, _) => return fail(&format!("there is no action '{other}' (replace, create, append, delete or move)")),
    };
    Ok(Step { path, action })
}

/// Hunk lines → the lines before and after. A line without a prefix is taken
/// as context (models drop the space in front of empty lines). `marked`: the
/// blank in front of the others is no part of them.
fn hunk_lines(lines: &[&str], marked: bool) -> Lines {
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for l in lines {
        match l.chars().next() {
            Some('+') => new.push(l[1..].to_string()),
            Some('-') => old.push(l[1..].to_string()),
            c => {
                let text = if marked && c == Some(' ') { &l[1..] } else { l };
                old.push(text.to_string());
                new.push(text.to_string());
            }
        }
    }
    (old, new)
}

fn unquote(path: &str) -> String {
    let p = path.trim().trim_matches(['"', '\'']);
    p.split('\t').next().unwrap_or(p).trim().to_string()
}

/// Reads a `*** Begin Patch` envelope or a unified diff.
fn steps_from_text(text: &str) -> Result<Vec<Edit>, String> {
    let text = text.replace("\r\n", "\n");
    let mut lines: Vec<&str> = text.lines().collect();
    // A diff in a fence of Markdown: the closing one is no line of a file.
    let inked = |l: &&str| !l.trim().is_empty();
    if let Some(from) = lines.iter().position(|l| inked(l)).filter(|i| lines[*i].trim_start().starts_with("```")) {
        let to = lines.iter().rposition(|l| inked(l)).filter(|i| *i > from && lines[*i].trim() == "```").unwrap_or(lines.len());
        lines = lines[from + 1..to].to_vec();
    }
    let envelope = lines.iter().any(|l| l.starts_with("*** Update File:") || l.starts_with("*** Add File:") || l.starts_with("*** Delete File:"));
    let steps = if envelope { envelope_steps(&lines) } else { diff_steps(&lines) };
    if steps.is_empty() {
        return Err("the patch text has no file sections. Use '*** Begin Patch', then '*** Update File: <path>' with '@@' hunks of ' ', '-' and '+' lines, '*** Add File: <path>' with '+' lines, or '*** Delete File: <path>', then '*** End Patch'.".into());
    }
    Ok(steps)
}

/// "-12,3 +12,4 @@ fn name" → (12, 3) and "fn name".
fn diff_header(t: &str) -> Option<((usize, usize), &str)> {
    let (ranges, heading) = t.strip_prefix('-')?.split_once("@@")?;
    let old = ranges.split_once('+')?.0.trim();
    let (line, count) = old.split_once(',').unwrap_or((old, "1"));
    Some(((line.parse().ok()?, count.parse().ok()?), heading.trim()))
}

fn hunks(body: &[&str]) -> Vec<Hunk> {
    // Without a change between them several `@@` lines describe one place.
    fn flush(cur: &mut Vec<&str>, spot: &mut Spot, out: &mut Vec<Hunk>) {
        if cur.iter().any(|l| l.starts_with(['+', '-'])) {
            while cur.last().is_some_and(|l| l.is_empty()) {
                cur.pop();
            }
            let unmarked = cur.iter().any(|l| l.starts_with(' ')).then(|| hunk_lines(cur, false));
            out.push(Hunk { spot: std::mem::take(spot), lines: hunk_lines(cur, true), unmarked });
        }
        cur.clear();
    }
    let mut out = Vec::new();
    let mut spot = Spot::default();
    let mut cur: Vec<&str> = Vec::new();
    for l in body {
        if let Some(a) = l.strip_prefix("@@") {
            flush(&mut cur, &mut spot, &mut out);
            let a = a.trim();
            if let Some((line, heading)) = diff_header(a) {
                (spot.line, spot.heading) = (Some(line), heading.to_string());
            } else {
                let a = a.trim_end_matches("@@").trim();
                if !a.is_empty() {
                    spot.anchors.push(a.to_string());
                }
            }
        } else if l.starts_with("*** End of File") {
            spot.at_end = true;
        } else if !l.starts_with("\\ No newline") {
            cur.push(l);
        }
    }
    flush(&mut cur, &mut spot, &mut out);
    out
}

/// The lines (1-based) behind line `from` that `want` means: the very same,
/// else those with it as whole words (`class B` is not in `class Base`), else
/// those that hold it at all.
fn lines_like(lines: &[&str], want: &str, from: usize) -> Vec<usize> {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let whole = |l: &str| l.match_indices(want).any(|(i, m)| !(word(l[..i].chars().next_back()) && word(want.chars().next())) && !(word(l[i + m.len()..].chars().next()) && word(want.chars().next_back())));
    let all = |fits: &dyn Fn(&str) -> bool| lines.iter().enumerate().skip(from).filter(|(_, l)| fits(l)).map(|(i, _)| i + 1).collect::<Vec<_>>();
    [all(&|l| l.trim() == want), all(&whole), all(&|l| l.contains(want))].into_iter().find(|v| !v.is_empty()).unwrap_or_default()
}

/// The line the last of `anchors` is at, each looked for behind the one before
/// it, and all lines the first one could mean. `Err`: the one that is not there.
fn anchor_line(lines: &[&str], anchors: &[String], from: usize) -> Result<(usize, Vec<usize>), String> {
    let (mut at, mut first) = (from, Vec::new());
    for a in anchors {
        let hits = lines_like(lines, a, at);
        at = *hits.first().ok_or_else(|| a.clone())?;
        if first.is_empty() {
            first = hits;
        }
    }
    Ok((at, first))
}

/// An `@@` line that is nowhere in the file, and what it may have meant.
fn no_anchor(lines: &[&str], anchor: &str, name: &str) -> String {
    let near = lines.iter().enumerate().map(|(i, l)| (super::repair::likeness(l.trim(), anchor), i)).max_by(|a, b| a.0.total_cmp(&b.0)).filter(|(s, _)| *s >= 0.5);
    let near = near.map(|(_, i)| format!(" The closest is line {}: `{}`.", i + 1, lines[i].trim().chars().take(200).collect::<String>())).unwrap_or_default();
    format!("the line `{anchor}` that @@ names is not in {name}.{near}")
}

/// The changes of one file section, each an edit of its own.
fn hunk_steps(path: &str, hunks: Vec<Hunk>) -> impl Iterator<Item = Edit> + '_ {
    hunks.into_iter().enumerate().map(move |(i, hunk)| Ok(Step { path: path.to_string(), action: Action::Hunk { hunk, first: i == 0 } }))
}

fn envelope_steps(lines: &[&str]) -> Vec<Edit> {
    let is_head = |l: &str| l.starts_with("*** ") && !l.starts_with("*** End of File") && !l.starts_with("*** Move to:");
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        i += 1;
        let from = i;
        while i < lines.len() && !is_head(lines[i]) {
            i += 1;
        }
        let body = &lines[from..i];
        if let Some(p) = l.strip_prefix("*** Add File:") {
            let text: Vec<&str> = body.iter().map(|l| l.strip_prefix('+').unwrap_or(l)).collect();
            out.push(Ok(Step { path: unquote(p), action: Action::Create(if text.is_empty() { String::new() } else { format!("{}\n", text.join("\n")) }) }));
        } else if let Some(p) = l.strip_prefix("*** Delete File:") {
            out.push(Ok(Step { path: unquote(p), action: Action::Delete }));
        } else if let Some(p) = l.strip_prefix("*** Update File:") {
            let path = unquote(p);
            let (to, body) = match body.first().and_then(|b| b.strip_prefix("*** Move to:")) {
                Some(t) => (Some(unquote(t)), &body[1..]),
                None => (None, body),
            };
            let h = hunks(body);
            if h.is_empty() && to.is_none() {
                out.push(Err(Unread { path: path.clone(), why: "its section has no '-' or '+' lines".into() }));
            }
            out.extend(hunk_steps(&path, h));
            if let Some(to) = to {
                out.push(Ok(Step { path, action: Action::Move(to) }));
            }
        }
    }
    out
}

/// The names of `diff --git a/x b/x`, where both are the same.
fn git_name(names: &str) -> Option<String> {
    let half = names.len() / 2;
    let (a, b) = (names.get(..half)?, names.get(half + 1..)?);
    let own = |t: &str, side: &str| unquote(t).strip_prefix(side).map(str::to_string).unwrap_or_else(|| unquote(t));
    Some(own(b, "b/")).filter(|n| *n == own(a, "a/"))
}

/// A diff, one file after the other. Each begins with git's own lines
/// (`diff --git`, `rename from`), or with `---` and `+++`.
fn diff_steps(lines: &[&str]) -> Vec<Edit> {
    let side = |l: &str| -> Option<String> {
        let p = unquote(l);
        (p != "/dev/null").then(|| p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(&p).to_string())
    };
    let sides = |i: usize| Some((lines.get(i)?.strip_prefix("--- ")?, lines.get(i + 1)?.strip_prefix("+++ ")?));
    let git = |i: usize| lines.get(i).and_then(|l| l.strip_prefix("diff --git "));
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if git(i).is_none() && sides(i).is_none() {
            i += 1;
            continue;
        }
        let names = git(i);
        let from = i + usize::from(names.is_some());
        let at = (from..lines.len()).find(|n| sides(*n).is_some() || git(*n).is_some() || lines[*n].starts_with("@@")).unwrap_or(lines.len());
        let (head, pair) = (&lines[from..at], sides(at));
        let from = at + if pair.is_some() { 2 } else { 0 };
        i = (from..lines.len()).find(|n| sides(*n).is_some() || git(*n).is_some()).unwrap_or(lines.len());
        let body = &lines[from..i];
        let says = |what: &str| head.iter().find_map(|l| l.strip_prefix(what)).map(unquote);
        let is = |what: &str| head.iter().any(|l| l.starts_with(what));
        let name = || names.and_then(git_name).unwrap_or_else(|| names.unwrap_or_default().to_string());
        let (old, new) = match (pair, says("rename from "), says("rename to ")) {
            (Some((a, b)), ..) => (side(a), side(b)),
            (None, Some(a), Some(b)) => (Some(a), Some(b)),
            _ => (Some(name()).filter(|_| !is("new file mode")), Some(name()).filter(|_| !is("deleted file mode"))),
        };
        let unread = |path: String, why: &str| Err(Unread { path, why: why.to_string() });
        if let Some(from) = says("copy from ") {
            out.push(unread(says("copy to ").unwrap_or_default(), &format!("it is a copy of {from}, which a patch cannot make: copy the file with exec first, then send the changes to the copy")));
            continue;
        }
        let binary = is("Binary files ") || is("GIT binary patch");
        match (old, new) {
            (Some(path), None) => out.push(Ok(Step { path, action: Action::Delete })),
            (_, Some(path)) if binary => out.push(unread(path, "it is a binary file, whose content a patch as text cannot change")),
            (None, Some(path)) => {
                let text: String = body.iter().filter_map(|l| l.strip_prefix('+')).map(|l| format!("{l}\n")).collect();
                out.push(Ok(Step { path, action: Action::Create(text) }));
            }
            (Some(old), Some(new)) => {
                let hunks = hunks(body);
                if hunks.is_empty() && old == new {
                    let why = if is("old mode ") { "only its mode changes there, which this tool does not do: leave it out" } else { "its section has no '-' or '+' lines" };
                    out.push(unread(old.clone(), why));
                }
                out.extend(hunk_steps(&old, hunks));
                if old != new {
                    out.push(Ok(Step { path: old, action: Action::Move(new) }));
                }
            }
            (None, None) => {}
        }
    }
    out
}

fn steps(args: &Value) -> Result<Vec<Edit>, String> {
    let mut steps = named_steps(args)?;
    // A patch that came through the shell is seen from the folder it ran in.
    if let Some(dir) = field(args, &["working_dir"]).map(str::trim).filter(|d| !d.is_empty()) {
        let inside = |p: &mut String| *p = Path::new(&native_path(dir)).join(native_path(p)).to_string_lossy().into_owned();
        for s in steps.iter_mut().flatten() {
            inside(&mut s.path);
            if let Action::Move(to) = &mut s.action {
                inside(to);
            }
        }
    }
    Ok(steps)
}

fn named_steps(args: &Value) -> Result<Vec<Edit>, String> {
    let outer = field(args, PATH).unwrap_or("");
    if let Some(text) = field(args, &["patch", "input", "diff", "patch_text"]).filter(|t| !t.trim().is_empty()) {
        let mut steps = steps_from_text(text)?;
        // Edits beside the patch are meant as well.
        if let Some(more) = args.get("edits").filter(|e| e.as_array().is_some_and(|a| !a.is_empty())) {
            steps.extend(steps_from_edits(more, outer)?);
        }
        return Ok(steps);
    }
    match args.get("edits").or_else(|| args.get("changes")) {
        Some(e) => steps_from_edits(e, outer),
        // One edit given without the list around it.
        None if !outer.is_empty() => Ok(vec![read_edit(args, outer)]),
        None => Err("missing 'edits' array".into()),
    }
}

/// What each step of a call replaces and what it puts there (empty for
/// what it only creates or appends), for the owner's forbidden phrases: a
/// phrase counts only where a call adds it. `None` when the call cannot be
/// read (it will be refused as it stands); an edit that cannot be read writes
/// nothing.
pub fn texts(args: &Value) -> Option<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for s in named_steps(args).ok()?.into_iter().flatten() {
        match s.action {
            Action::Replace { old, new, .. } => out.push((old, new)),
            Action::Append(t) | Action::Create(t) => out.push((String::new(), t)),
            // One section is one text: what moves inside it is not new.
            Action::Hunk { hunk, first: false } => {
                if let Some((old, new)) = out.last_mut() {
                    let (o, n) = hunk.texts();
                    old.push_str(&format!("\n{o}"));
                    new.push_str(&format!("\n{n}"));
                }
            }
            Action::Hunk { hunk, .. } => out.push(hunk.texts()),
            Action::Delete | Action::Move(_) => {}
        }
    }
    Some(out)
}

/// Every path a call of `apply_patch` touches, as the call names them (seen
/// from its `working_dir`): of edits, patch text and diffs, moves with both.
pub fn paths(args: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in steps(args).unwrap_or_default() {
        let names = match s {
            Ok(Step { path, action: Action::Move(to) }) => vec![path, to],
            Ok(Step { path, .. }) | Err(Unread { path, .. }) => vec![path],
        };
        for n in names {
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// What one step of a call does to its file, for the owner's rules.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Text it takes out, and what it puts there.
    Text { old: String, new: String },
    /// A new file with this text, or text behind what a file holds.
    Added(String),
    Deleted,
    MovedTo(String),
}

/// Every step of a call with the file it is about, as the tool finds it; an
/// edit that cannot be read does nothing. `None` when the call cannot be read
/// (it will be refused as it stands).
pub fn effects(args: &Value) -> Option<Vec<(String, Effect)>> {
    let mut out = Vec::new();
    for s in steps(args).ok()?.into_iter().flatten() {
        let effect = match s.action {
            Action::Replace { old, new, .. } => Effect::Text { old, new },
            Action::Append(t) | Action::Create(t) => Effect::Added(t),
            Action::Hunk { hunk, .. } => {
                let (old, new) = hunk.texts();
                Effect::Text { old, new }
            }
            Action::Delete => Effect::Deleted,
            Action::Move(to) => Effect::MovedTo(to),
        };
        out.push((s.path, effect));
    }
    Some(out)
}

/// The files a call would change, for checkpoints: of a link that is deleted or
/// moved the link itself, also in the steps behind that one.
pub fn touched(args: &Value, scope: &WorkspaceScope) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    // Links a step has taken away: what comes in their stead is written there, and not
    // into the file they led to (see `Stage::open`).
    let mut gone: Vec<PathBuf> = Vec::new();
    let at = |name: &str, goes: bool, gone: &[PathBuf]| {
        let link = if goes || !gone.is_empty() { link_at(name, scope).filter(|l| goes || gone.contains(l)) } else { None };
        resolve_file(name, scope).ok().map(|p| link.unwrap_or(p))
    };
    for s in steps(args).unwrap_or_default() {
        let (name, goes, to) = match s {
            Ok(Step { path, action: Action::Move(to) }) => (path, true, Some(to)),
            Ok(Step { path, action }) => (path, action == Action::Delete, None),
            Err(Unread { path, .. }) => (path, false, None),
        };
        let from = at(&name, goes, &gone);
        let to = to.map(|t| at(&t, false, &gone));
        // (Nothing is moved to where something is: then the link stays, and is written through.)
        if goes && to.as_ref().is_none_or(|t| t.as_ref().is_some_and(|t| !t.exists() && !out.contains(t))) {
            gone.extend(from.clone().filter(|p| p.is_symlink()));
        }
        for p in from.into_iter().chain(to.flatten()) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// The link to a file that `name` is itself, when it is one: [`resolve_file`] gives
/// the file it leads to.
pub fn link_at(name: &str, scope: &WorkspaceScope) -> Option<PathBuf> {
    let given = Path::new(name.trim());
    let folder = given.parent().map(Path::to_string_lossy).filter(|f| !f.is_empty()).unwrap_or(".".into());
    let at = resolve_file(&folder, scope).ok()?.join(given.file_name()?);
    (at.is_symlink() && at.is_file()).then_some(at)
}

/// A patch sent through the shell.
#[derive(Debug, PartialEq)]
pub struct InCommand {
    pub patch: String,
    /// The folder of `cd dir && apply_patch …`.
    pub dir: Option<String>,
    /// What else the command would do.
    pub rest: String,
}

/// Patch text inside a shell command (`apply_patch <<'EOF' …`): GPT models
/// often reach for the shell.
pub fn in_command(command: &str) -> Option<InCommand> {
    static HEAD: OnceLock<regex::Regex> = OnceLock::new();
    let head = HEAD.get_or_init(|| regex::Regex::new(r#"^\s*(?:(?:cd|pushd)\s+(?:"([^"]+)"|'([^']+)'|([^\s;&|]+))\s*(?:&&|;|\n)\s*)?apply_?patch\b"#).expect("pattern"));
    let found = head.captures(command)?;
    let dir = (1..=3).find_map(|i| found.get(i)).map(|m| m.as_str().to_string());
    let from = command.find("*** Begin Patch")?;
    let mut to = command[from..].find("*** End Patch").map(|e| from + e + "*** End Patch".len()).unwrap_or(command.len());
    // The heredoc's own words: `<<'EOF'` in front, `EOF` behind; `@'` and `'@` in PowerShell.
    let mut front = command.get(found.get(0)?.end()..from)?.trim().to_string();
    let mut back = command[to..].trim();
    if let Some(at) = front.find("<<") {
        let word = front[at + 2..].trim_start_matches(['-', ' ']);
        // (In quotes it may have blanks: `<<'*** End Patch'`.)
        let quoted = word.chars().next().filter(|q| matches!(q, '\'' | '"')).and_then(|q| word[1..].find(q)).map(|n| word[..n + 2].to_string());
        let mark = quoted.unwrap_or_else(|| word.chars().take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|')).collect());
        let end = at + front[at..].find(&mark)? + mark.len();
        front.replace_range(at..end, "");
        let mark = mark.trim_matches(['\'', '"']);
        back = back.strip_prefix(mark).unwrap_or(back);
        // Without its last line the patch would take that word for text.
        if let Some(text) = command[..to].trim_end().strip_suffix(mark).filter(|t| t.ends_with('\n')) {
            to = text.trim_end().len();
        }
    }
    let bare = |t: &str| t.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '@' | ')' | '(')).to_string();
    let rest = [bare(&front), bare(back)].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
    Some(InCommand { patch: command[from..to].to_string(), dir, rest })
}

// ---------------------------------------------------------------- applying

/// One file while the patch is tried.
struct Staged {
    path: PathBuf,
    /// Content on disk; `None` when there is no such file.
    before: Option<Vec<u8>>,
    old_text: String,
    encoding: Encoding,
    /// `None` with no `raw`: the file will be deleted.
    text: Option<String>,
    /// Content that is not text: it can only be moved or deleted.
    raw: Option<Vec<u8>>,
    moved_from: Option<PathBuf>,
    /// This is a link that was deleted or moved, and the file it leads to, which
    /// stays. What comes in its stead is a file of its own.
    link: Option<PathBuf>,
    /// Files with the same number are written all or none: a move ties two.
    group: usize,
    notes: Vec<String>,
    /// First and last line of each change, and whether it was a loose match.
    places: Vec<(usize, usize, bool)>,
    /// Where the last hunk of the current section ended.
    trail: Trail,
}

/// How far the hunks of one section have come.
#[derive(Clone, Default)]
struct Trail {
    /// Lines the file had before the first of them.
    lines: usize,
    after: usize,
    /// What the hunk before named.
    anchors: Option<Vec<String>>,
    /// One did not fit: the order of the others says less.
    broken: bool,
}

impl Staged {
    fn lines(&self) -> usize {
        self.text.as_deref().unwrap_or("").matches('\n').count()
    }

    fn holds_nothing(&self) -> bool {
        self.text.is_none() && self.raw.is_none()
    }

    /// Text went in or out: places below it move along.
    fn changed(&mut self, first: usize, last: usize, now_to: usize, loose: bool) {
        for p in self.places.iter_mut().filter(|p| p.0 > last) {
            (p.0, p.1) = (p.0 + now_to - last, p.1 + now_to - last);
        }
        self.places.push((first, now_to, loose));
    }

    /// The bytes the file will have; `None`: it will not be there.
    fn after(&self, scope: &WorkspaceScope) -> Result<Option<Vec<u8>>, String> {
        match &self.text {
            Some(t) => text_file::encode(t, text_file::encoding_after(&self.path, &self.old_text, self.encoding, t, scope)).map(Some),
            None => Ok(self.raw.clone()),
        }
    }
}

struct Stage<'a> {
    cx: &'a FileCtx<'a>,
    files: Vec<Staged>,
}

impl Stage<'_> {
    fn open(&mut self, name: &str) -> Result<usize, String> {
        let path = resolve_file(name, self.cx.scope).map_err(|(_, m)| m)?;
        // (A link that went by an edit before this one leads nowhere any more.)
        let links = self.files.iter().any(|f| f.link.is_some());
        let path = if links { link_at(name, self.cx.scope).filter(|l| self.files.iter().any(|f| f.path == *l)).unwrap_or(path) } else { path };
        if let Some(i) = self.files.iter().position(|f| f.path == path) {
            return Ok(i);
        }
        if path.is_dir() {
            return Err(format!("{name} is a folder"));
        }
        let before = text_file::read_if_there(&path).map_err(|e| format!("{name}: {}", text_file::explain(&e)))?;
        let (mut text, mut encoding, mut raw) = (None, Encoding::Utf8, None);
        if let Some(b) = &before {
            match text_file::decode(b) {
                Ok((t, e)) => (text, encoding) = (Some(t), e),
                Err(_) => raw = Some(b.clone()),
            }
        }
        let group = self.files.len();
        self.files.push(Staged { path, before, old_text: text.clone().unwrap_or_default(), encoding, text, raw, moved_from: None, link: None, group, notes: Vec::new(), places: Vec::new(), trail: Trail::default() });
        Ok(group)
    }

    /// When `name`, which was opened as the file `i`, is a link to it: the link, with
    /// what the file holds now.
    fn link(&mut self, name: &str, i: usize) -> Option<usize> {
        let f = &self.files[i];
        let path = link_at(name, self.cx.scope).filter(|l| *l != f.path)?;
        let group = self.files.len();
        let link = Staged { path, before: f.before.clone(), old_text: f.old_text.clone(), encoding: f.encoding, text: f.text.clone(), raw: f.raw.clone(), moved_from: None, link: Some(f.path.clone()), group, notes: Vec::new(), places: Vec::new(), trail: Trail::default() };
        self.files.push(link);
        Some(group)
    }

    /// Tries one edit; returns the file it changed. An edit that does not fit
    /// leaves everything as it was.
    fn step(&mut self, s: &Step) -> Result<usize, String> {
        let name = s.path.as_str();
        let i = self.open(name)?;
        // (Also when the file it leads to has gone before it.)
        if s.action == Action::Delete {
            if let Some(l) = self.link(name, i) {
                let f = &mut self.files[l];
                (f.text, f.raw, f.old_text) = (None, None, String::new());
                return Ok(l);
            }
        }
        if self.files[i].raw.is_some() && !matches!(s.action, Action::Delete | Action::Move(_)) {
            return Err(format!("{name} is a binary file"));
        }
        if self.files[i].holds_nothing() && !matches!(s.action, Action::Append(_) | Action::Create(_)) {
            let gone = &self.files[i];
            return Err(match self.files.iter().find(|f| f.moved_from.as_ref() == Some(&gone.path)) {
                Some(to) => format!("an earlier edit of this call moved {name} to {}", shown(self.cx.scope, &to.path)),
                None if gone.before.is_some() => format!("an earlier edit of this call deleted {name}"),
                None => super::files::not_found(name, &gone.path, self.cx.scope),
            });
        }
        match &s.action {
            Action::Replace { old, new, all, line } => {
                self.change(i, name, (old.as_str(), new.as_str()), None, &Pick { all: *all, line: *line, ..Pick::default() }, true)?;
            }
            Action::Hunk { hunk, first } => {
                let f = &mut self.files[i];
                if *first {
                    f.trail = Trail { lines: f.lines(), ..Trail::default() };
                }
                let grown = f.lines() as i64 - f.trail.lines as i64;
                // The same @@ lines once more: the next change in that function.
                let again = f.trail.anchors.as_ref() == Some(&hunk.spot.anchors);
                let after = f.trail.after;
                let done = self.hunk(i, name, hunk, after, grown, again);
                let t = &mut self.files[i].trail;
                t.anchors = Some(hunk.spot.anchors.clone());
                match done {
                    Ok(end) => t.after = end,
                    Err(e) => {
                        t.broken = true;
                        return Err(e);
                    }
                }
            }
            Action::Create(new) | Action::Append(new) => {
                if let Some(line) = edit_match::omission(new, "", &self.files[i].old_text) {
                    return Err(omission_error(name, &line));
                }
                if let Some(why) = Some(new).filter(|t| !t.trim().is_empty()).and_then(|_| super::files::no_text_format(name, &self.files[i].path)) {
                    return Err(why);
                }
                let appends = matches!(s.action, Action::Append(_));
                let f = &mut self.files[i];
                let new = &text_file::restored(&f.old_text, new);
                match &mut f.text {
                    Some(t) if !t.trim().is_empty() => {
                        let eol = edit_match::line_break(t);
                        let new = edit_match::with_line_breaks(new, eol);
                        if *t == new && !appends {
                            return Ok(i);
                        }
                        let lines = t.lines().count();
                        if !appends {
                            return Err(format!("{name} exists already ({lines} lines) and stays as it is. To change a part of it give old_text (in patch text: '*** Update File'); to add at its end use action \"append\"; to replace all of it use write_file."));
                        }
                        if !t.ends_with('\n') && !new.starts_with(['\n', '\r']) {
                            t.push_str(eol);
                        }
                        t.push_str(&new);
                        f.notes.push(format!("appended at its end, from line {} on", lines + 1));
                    }
                    _ => {
                        let text = text_file::breaks_for_new(&f.path, new);
                        if f.before.is_none() {
                            f.encoding = text_file::encoding_for_new(&f.path, &text, self.cx.scope);
                        }
                        f.text = Some(text);
                    }
                }
            }
            Action::Delete => {
                self.files[i].text = None;
                self.files[i].raw = None;
            }
            Action::Move(to) => {
                let j = self.open(to)?;
                if j == i {
                    return Err(format!("{name} is moved onto itself"));
                }
                if !self.files[j].holds_nothing() {
                    return Err(format!("cannot move {name}: {to} exists already"));
                }
                let i = self.link(name, i).unwrap_or(i);
                let (one, other) = (self.files[i].group, self.files[j].group);
                self.files.iter_mut().filter(|f| f.group == other).for_each(|f| f.group = one);
                let f = &mut self.files[i];
                let (text, raw, encoding, old_text, from) = (f.text.take(), f.raw.take(), f.encoding, f.old_text.clone(), f.path.clone());
                let (notes, places) = (std::mem::take(&mut f.notes), std::mem::take(&mut f.places));
                let t = &mut self.files[j];
                (t.text, t.raw, t.encoding, t.old_text, t.moved_from, t.notes, t.places) = (text, raw, encoding, old_text, Some(from), notes, places);
                return Ok(j);
            }
        }
        Ok(i)
    }

    /// Replaces text in a staged file, `hunk` the lines of it where they stand
    /// there just so; returns the line the change ended at. Unless the place is
    /// `sure`, others that fit as well are told.
    fn change(&mut self, i: usize, name: &str, (old, new): (&str, &str), hunk: Option<&Hunk>, pick: &Pick, sure: bool) -> Result<usize, String> {
        let hay = self.files[i].text.clone().unwrap_or_default();
        if old == new {
            return Err(format!("old_text and new_text are the same for {name}"));
        }
        if let Some(line) = edit_match::omission(new, old, &hay) {
            return Err(omission_error(name, &line));
        }
        let readings = hunk.into_iter().flat_map(|h| std::iter::once(&h.lines).chain(&h.unmarked));
        let exact = readings.into_iter().find_map(|(old, new)| edit_match::edit_lines(&hay, old, new, name, pick));
        let e = exact.unwrap_or_else(|| edit_staged(&self.files[i].old_text, &hay, old, new, name, pick))?;
        let f = &mut self.files[i];
        if !sure && !e.others.is_empty() && pick.near != Some(e.first_line) {
            let others: Vec<String> = e.others.iter().take(6).map(usize::to_string).collect();
            let others = others.join(", ");
            if f.trail.broken {
                return Err(format!("the old text is at line {} of {name} and also at line {others}, and the change before it, which would have told which one is meant, did not fit. Name the place with an @@ line (its class or function)", e.first_line));
            }
            f.notes.push(format!("line {}: the same text is also at line {others}; if another place was meant, name it with an @@ line (its class or function)", e.first_line));
        }
        for note in e.how.note().map(str::to_string).into_iter().chain(e.note) {
            f.notes.push(format!("line {}: {note}", e.first_line));
        }
        f.text = Some(e.text);
        f.changed(e.first_line, e.last_line, e.now_to, e.how.rewrites());
        Ok(e.now_to)
    }

    /// One hunk of patch text, behind line `after`, where the last one ended;
    /// `grown`: lines the hunks before it added; `again`: it names the same
    /// place as the one before. Returns the line it ended at.
    fn hunk(&mut self, i: usize, name: &str, h: &Hunk, after: usize, grown: i64, again: bool) -> Result<usize, String> {
        let hay = self.files[i].text.clone().unwrap_or_default();
        let all: Vec<&str> = hay.lines().collect();
        let Spot { anchors, line, heading, at_end } = &h.spot;
        let line = line.map(|(n, count)| ((n as i64 + grown).max(0) as usize, count));
        // What is named may also stand above: the function the last hunk was in,
        // where the order of the hunks says the rest, or hunks out of order.
        let (anchor, above) = match anchor_line(&all, anchors, after) {
            Ok(found) => (Ok(found), false),
            Err(_) => match anchor_line(&all, anchors, 0) {
                Ok((at, first)) if again || first.len() > 1 => (Ok((after.max(at), vec![at])), true),
                other => (other, false),
            },
        };
        let (old, new) = &h.lines;
        let eol = edit_match::line_break(&hay);
        let empty = |l: &str| l.trim().is_empty();
        if old.iter().all(|l| empty(l)) {
            let lines: Vec<&str> = hay.split_inclusive('\n').collect();
            let text = |new: &[String]| new.iter().map(|l| format!("{l}{eol}")).collect::<String>();
            // Empty lines are the same everywhere: the ones at the line number
            // or right behind the @@ line are meant.
            let named = line.map(|(n, _)| n.saturating_sub(1)).or(anchor.as_ref().ok().filter(|(_, first)| first.len() == 1).map(|(at, _)| *at));
            if let Some(at) = named.filter(|at| !old.is_empty() && all.get(*at..at + old.len()).is_some_and(|l| l.iter().all(|l| empty(l)))) {
                self.files[i].text = Some(lines[..at].concat() + &text(new) + &lines[at + old.len()..].concat());
                self.files[i].changed(at + 1, at + old.len(), at + new.len(), false);
                return Ok(at + new.len());
            }
            if new.iter().filter(|l| empty(l)).count() < old.len() {
                return Err(format!("this change takes only empty lines out of {name}, and those are the same everywhere: give the unchanged lines above and below them, too"));
            }
            // Only additions: nothing but the @@ line tells where.
            let at = match (&anchor, line) {
                (Err(a), _) => return Err(format!("{} Copy it from the file, or give a few unchanged lines around the new ones.", no_anchor(&all, a, name))),
                (Ok((at, first)), _) if !anchors.is_empty() => {
                    if first.len() > 1 {
                        let places: Vec<String> = first.iter().take(10).map(usize::to_string).collect();
                        return Err(format!("{name} has more than one line like `{}` (lines {}). Put an @@ line in front that tells them apart (the class or function around it), or give a few unchanged lines around the new ones.", anchors[0], places.join(", ")));
                    }
                    *at
                }
                _ if *at_end => all.len(),
                // "-5,0": behind line 5.
                (_, Some((n, count))) => if count == 0 { n } else { n.saturating_sub(1) },
                _ => all.len(),
            };
            let at = at.min(lines.len());
            let mut whole: String = lines[..at].concat();
            if !whole.is_empty() && !whole.ends_with('\n') {
                whole.push_str(eol);
            }
            self.files[i].text = Some(whole + &text(new) + &lines[at..].concat());
            self.files[i].changed(at + 1, at, at + new.len(), false);
            return Ok(at + new.len());
        }
        let (mut old, mut new) = h.texts();
        // An empty line in their stead is not the same as none.
        if h.lines.1.len() == 1 && new.is_empty() {
            (old, new) = (old + "\n", "\n".into());
        }
        let texts = (old.as_str(), new.as_str());
        // In order first (the anchor line itself may be part of the hunk); a
        // hunk out of order is still found when it is unique.
        let mut pick = Pick { after: Some(after), near: line.map(|l| l.0), last: *at_end, ..Default::default() };
        let mut sure = *at_end;
        match &anchor {
            // Without that line the text alone has to say where it belongs.
            Err(a) => {
                let note = no_anchor(&all, a, name);
                let end = self.change(i, name, texts, Some(h), &Pick::default(), true).map_err(|e| format!("{note} {e}"))?;
                self.files[i].notes.push(format!("{note} The old text was found at one place only, so it was changed there"));
                return Ok(end);
            }
            Ok((at, first)) if !anchors.is_empty() => {
                pick.after = Some(if above { *at } else { at - 1 });
                sure |= first.len() == 1;
            }
            _ if !heading.is_empty() => {
                if let Some(at) = lines_like(&all, heading, after).first() {
                    pick.after = Some(at - 1);
                }
            }
            _ => {}
        }
        self.change(i, name, texts, Some(h), &pick, sure)
    }
}

pub fn omission_error(name: &str, line: &str) -> String {
    format!("the new text for {name} contains the placeholder line `{line}`, which would be written into the file as it is. Write the full text, or use smaller replacements that leave the unchanged parts out of both old_text and new_text.")
}

/// Edits that are not in the files: their numbers, the file, and why.
struct Failed {
    edits: Vec<usize>,
    path: String,
    why: String,
}

/// Writes files that belong together; when one cannot be written, all of them
/// are put back as they were.
fn write_together(files: &[Staged], plan: &[(usize, Option<Vec<u8>>)]) -> Result<(), (usize, std::io::Error)> {
    for (n, (i, after)) in plan.iter().enumerate() {
        let f = &files[*i];
        let done = match after {
            // (In the stead of a link, not through it.)
            Some(b) if f.link.is_some() => text_file::remove(&f.path).and_then(|()| text_file::write_whole(&f.path, b, None)),
            Some(b) => text_file::write_whole(&f.path, b, f.before.as_deref()),
            None => text_file::remove(&f.path),
        };
        if let Err(e) = done {
            plan[..n].iter().rev().for_each(|(j, _)| text_file::put_back(&files[*j].path, files[*j].before.as_deref()));
            return Err((*i, e));
        }
    }
    Ok(())
}

/// "edit 3", "edits 3 and 5", "edits 3, 5 and 6".
fn named(edits: &[usize]) -> String {
    let all: Vec<String> = edits.iter().map(usize::to_string).collect();
    match all.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("edits {} and {last}", rest.join(", ")),
        _ => format!("edit {}", all.concat()),
    }
}

pub fn apply_patch(cx: &FileCtx, args: &Value) -> ToolExecutionResult {
    let edits = match steps(args) {
        Ok(s) if s.is_empty() => return err("the patch has no edits"),
        Ok(s) => s,
        Err(e) => return err(&e),
    };
    let dry = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let mut stage = Stage { cx, files: Vec::new() };
    let mut failed: Vec<Failed> = Vec::new();
    // Which file each edit that fits went into.
    let mut fits: Vec<(usize, usize)> = Vec::new();
    for (n, e) in edits.iter().enumerate().map(|(i, e)| (i + 1, e)) {
        let done = match e {
            Ok(s) => stage.step(s).map_err(|why| (s.path.clone(), why)),
            Err(u) => Err((u.path.clone(), u.why.clone())),
        };
        match done {
            Ok(file) => fits.push((n, file)),
            Err((path, why)) => failed.push(Failed { edits: vec![n], path, why }),
        }
    }
    // A row that one edit took out and another one put in, or a copy of one: only the
    // file as it was still tells which byte its `�` stands for.
    for f in &mut stage.files {
        if let Some(t) = f.text.as_mut().filter(|t| t.contains('\u{fffd}')) {
            *t = text_file::restored(&f.old_text, t);
        }
    }
    // Later edits moved the lines: say where the closest text is now.
    for f in &mut failed {
        if let Some(Ok(Step { path, action: Action::Replace { old, new, all, line } })) = edits.get(f.edits[0] - 1).filter(|_| f.why.starts_with("old_text ")) {
            let now = resolve_file(path, cx.scope).ok().and_then(|p| stage.files.iter().find(|x| x.path == p)).and_then(|x| x.text.as_deref());
            if let Some(Err(why)) = now.map(|t| edit_text(t, old, new, path, &Pick { all: *all, line: *line, ..Pick::default() })) {
                f.why = why;
            }
        }
    }

    let mut plan: Vec<(usize, Option<Vec<u8>>)> = Vec::new();
    let mut groups: Vec<usize> = stage.files.iter().map(|f| f.group).collect();
    groups.sort_unstable();
    groups.dedup();
    for g in groups {
        let mut part: Vec<(usize, Option<Vec<u8>>)> = Vec::new();
        let mut why = None;
        for (i, f) in stage.files.iter().enumerate().filter(|(_, f)| f.group == g) {
            match f.after(cx.scope) {
                Ok(after) if after != f.before || f.link.is_some() => part.push((i, after)),
                Ok(_) => {}
                Err(e) => why = Some((i, e)),
            }
        }
        // What is moved stands in its new place before the old one goes.
        part.sort_by_key(|(_, after)| after.is_none());
        if why.is_none() && !dry {
            why = write_together(&stage.files, &part).err().map(|(i, e)| (i, format!("it could not be written: {}. The file is as it was", text_file::explain(&e))));
        }
        match why {
            None => plan.extend(part),
            Some((i, why)) => {
                let lost: Vec<usize> = fits.iter().filter(|(_, file)| stage.files[*file].group == g).map(|(n, _)| *n).collect();
                fits.retain(|(n, _)| !lost.contains(n));
                failed.push(Failed { edits: lost, path: shown(cx.scope, &stage.files[i].path), why });
            }
        }
    }
    plan.sort_by_key(|(i, _)| *i);
    failed.sort_by_key(|f| f.edits.first().copied());

    let was_link = |f: &Staged| match &f.link {
        Some(to) if !plan.iter().any(|(j, after)| after.is_none() && stage.files[*j].path == *to) => format!(" (it was a link; {}, the file it led to, stays)", shown(cx.scope, to)),
        _ => String::new(),
    };
    let source = |f: &Staged| f.moved_from.as_ref().and_then(|from| stage.files.iter().find(|x| x.path == *from));
    if !dry {
        // What was moved is known as far as it was in its old place.
        let moved = plan.iter().filter(|(_, after)| after.is_some()).map(|(i, _)| &stage.files[*i]);
        let moves: Vec<(&Path, &Path)> = moved.filter_map(|f| source(f).map(|x| (x.link.as_ref().unwrap_or(&x.path).as_path(), f.path.as_path()))).collect();
        file_state::was_moved(cx.reader, &moves);
        plan.iter().filter(|(_, after)| after.is_none()).for_each(|(i, _)| file_state::was_removed(cx.reader, &stage.files[*i].path));
    }
    let mut rows = Vec::new();
    let mut events: Vec<Value> = Vec::new();
    for (i, after) in &plan {
        let f = &stage.files[*i];
        let name = shown(cx.scope, &f.path);
        let new_text = f.text.clone().unwrap_or_default();
        let created = f.before.is_none() && f.moved_from.is_none();
        let source = source(f);
        let mut ev = file_edit(cx.call_id, "apply_patch", &f.path, &f.old_text, &new_text, created);
        let stats = format!("+{}/-{}", ev["added"], ev["deleted"]);
        match (after, &f.moved_from) {
            (None, _) if plan.iter().any(|(j, _)| stage.files[*j].moved_from.as_ref() == Some(&f.path)) => continue,
            (None, _) => {
                ev["action"] = json!("delete");
                rows.push(format!("- deleted {name}{}", was_link(f)));
            }
            (Some(_), Some(from)) => {
                ev["action"] = json!("move");
                let changed = if f.old_text == new_text { String::new() } else { format!(" ({stats})") };
                rows.push(format!("- moved {} to {name}{changed}{}{}", shown(cx.scope, from), source.map(was_link).unwrap_or_default(), was_link(f)));
            }
            (Some(_), None) => rows.push(format!("- {} {name} ({stats}){}", if created { "created" } else { "updated" }, was_link(f))),
        }
        events.push(ev);
        rows.extend(f.notes.iter().map(|n| format!("  ({n})")));
        // (What was moved has brought its mark along.)
        if let Some(n) = after.as_deref().filter(|_| f.moved_from.is_none()).and_then(|b| text_file::mark_note(&f.path, f.before.as_deref(), b)) {
            rows.push(format!("  ({n})"));
        }
        let (Some(b), Some(_)) = (after, &f.text) else { continue };
        rows.extend(text_file::signs_note(&f.old_text, &new_text).map(|n| format!("  ({n})")));
        let old_hash = f.before.as_deref().map(file_state::hash);
        let stale = f.moved_from.is_none() && old_hash.is_some_and(|h| file_state::known(cx.reader, &f.path, h) == Known::Stale);
        if stale {
            rows.push("  (the file had changed on disk since you last read it, and those changes are kept)".into());
        }
        if !created {
            rows.extend(edit_match::moved(&f.old_text, &new_text).map(|m| format!("  ({m})")));
        }
        for (from, to, _) in f.places.iter().filter(|p| p.2 || stale).take(3) {
            rows.push(format!("  now there:\n{}", edit_match::numbered(&new_text, *from, *to)));
        }
        if !dry {
            match source.map_or(old_hash, |x| x.before.as_deref().map(file_state::hash)) {
                Some(old) => file_state::was_edited(cx.reader, &f.path, (&f.old_text, old), (&new_text, file_state::hash(b))),
                None => file_state::was_written(cx.reader, &f.path, file_state::hash(b)),
            }
        }
    }

    let body = rows.join("\n");
    let mut r = match (failed.is_empty(), rows.is_empty(), dry) {
        (true, true, _) => ok("The files already have this content; nothing changed.".into()),
        (true, _, true) => ok(format!("Dry run: every edit fits. Nothing was written.\n{body}")),
        (true, ..) => ok(format!("Patch applied:\n{body}")),
        (false, none, _) => {
            // An edit that named a file by the name it had before this call.
            let gone_to = |path: &str| {
                // (The old name is gone by now: compared as paths, not letter by letter.)
                let p = resolve_file(path, cx.scope).ok()?;
                plan.iter().map(|(i, _)| &stage.files[*i]).find(|f| f.moved_from.as_ref().is_some_and(|m| path_is_within(m, &p) && path_is_within(&p, m))).map(|f| shown(cx.scope, &f.path))
            };
            let mut numbers: Vec<usize> = failed.iter().flat_map(|f| f.edits.iter().copied()).collect();
            numbers.sort_unstable();
            let which = named(&numbers);
            let one = numbers.len() == 1;
            let reasons: Vec<String> = failed
                .iter()
                .enumerate()
                .map(|(k, f)| {
                    // The closest text of many misses would push out the first ones.
                    let why = if k < 6 { f.why.as_str() } else { f.why.lines().next().unwrap_or("") };
                    let now = gone_to(&f.path).filter(|n| !why.contains(n)).map(|n| format!(" (The file is {n} now.)")).unwrap_or_default();
                    if edits.len() == 1 {
                        return if f.path.is_empty() || why.contains(&f.path) { why.to_string() } else { format!("{}: {why}", f.path) };
                    }
                    let path = if f.path.is_empty() { String::new() } else { format!(" ({})", f.path) };
                    format!("{}{path}: {why}{now}", named(&f.edits))
                })
                .collect();
            let reasons = reasons.join("\n\n");
            if edits.len() == 1 {
                err(&reasons)
            } else if none {
                err(&format!("none of the {} edits is in the files; nothing was changed.\n\n{reasons}\n\nCorrect {} and send the call again.", edits.len(), if one { "it" } else { "them" }))
            } else {
                let (does, wrote) = if dry { ("would fit", "Nothing was written, this was a dry run. These would change") } else { ("are in the files", "Written") };
                err(&format!(
                    "{} of {} edits {does}, {which} {} not.\n\n{reasons}\n\n{wrote}:\n{body}\n\nSend only {which} again, corrected; do not repeat the others.",
                    edits.len() - numbers.len(),
                    edits.len(),
                    if one { "is" } else { "are" }
                ))
            }
        }
    };
    if !dry {
        r.file_edits = events;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Ws {
        dir: PathBuf,
        scope: WorkspaceScope,
        reader: String,
    }

    impl Ws {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("punibot-patch-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self { scope: WorkspaceScope::new(&dir.to_string_lossy(), true), dir, reader: uuid::Uuid::new_v4().to_string() }
        }
        fn run(&self, args: Value) -> ToolExecutionResult {
            apply_patch(&FileCtx { scope: &self.scope, reader: &self.reader, call_id: "c", max_chars: 32_000 }, &args)
        }
        fn read(&self, f: &str) -> String {
            String::from_utf8(fs::read(self.dir.join(f)).unwrap()).unwrap()
        }
        fn put(&self, f: &str, t: &str) {
            fs::write(self.dir.join(f), t).unwrap();
        }
    }

    impl Drop for Ws {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_fence_and_edits_beside_a_patch_are_read_as_meant() {
        let w = Ws::new();
        w.put("a.txt", "one\ntwo\nthree\n");
        let r = w.run(json!({ "patch": "```diff\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n```" }));
        assert!(!r.is_error && w.read("a.txt") == "one\nTWO\nthree\n", "{}", r.output);
        // A fence inside of a file stays there.
        let r = w.run(json!({ "patch": "*** Begin Patch\n*** Add File: doc.md\n+```\n+x\n+```\n*** End Patch", "edits": [{ "path": "b.txt", "action": "create", "new_text": "b\n" }] }));
        assert!(!r.is_error && w.read("doc.md") == "```\nx\n```\n" && w.read("b.txt") == "b\n", "{}", r.output);
        assert_eq!(paths(&json!({ "patch": "*** Begin Patch\n*** Delete File: c.txt\n*** End Patch", "edits": [{ "path": "d.txt", "action": "delete" }] })), ["c.txt", "d.txt"]);
        // Text is no workbook.
        let r = w.run(json!({ "edits": [{ "path": "a.xlsx", "action": "create", "new_text": "1,2\n" }] }));
        assert!(r.is_error && r.output.contains(".xlsx is no text format") && !w.dir.join("a.xlsx").exists(), "{}", r.output);
    }

    #[test]
    fn edits_crlf_files_and_reports_every_file() {
        let ws = Ws::new();
        ws.put("a.rs", "one\r\ntwo\r\nthree\r\n");
        ws.put("b.txt", "x\n");
        let r = ws.run(json!({ "edits": [
            { "path": "a.rs", "action": "replace", "old_text": "one\ntwo", "new_text": "one\n2" },
            { "path": "a.rs", "action": "replace", "old_text": "three", "new_text": "3\n4" },
            { "path": "b.txt", "action": "append", "new_text": "y" },
            { "path": "sub/new.md", "action": "add", "new_text": "# Hi\n" },
        ] }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("a.rs"), "one\r\n2\r\n3\r\n4\r\n");
        assert_eq!(ws.read("b.txt"), "x\ny");
        assert_eq!(ws.read("sub/new.md"), "# Hi\n");
        assert_eq!(r.file_edits.len(), 3);
        assert!(r.file_edits[0]["diff"].as_str().unwrap().contains("+2"));
        assert!(r.output.contains("- updated b.txt (+1/-0)\n  (appended at its end, from line 2 on)"), "{}", r.output);
        assert!(r.output.contains("- updated a.rs (+3/-2)") && r.output.contains("- created sub/new.md"), "{}", r.output);
    }

    #[test]
    fn creating_never_appends() {
        let ws = Ws::new();
        ws.put("a.py", "one\n");
        for edit in [json!({ "action": "add" }), json!({ "action": "create" }), json!({ "old_text": "" }), json!({ "action": "replace", "old_text": "" })] {
            let mut e = json!({ "path": "a.py", "new_text": "all of it\n" });
            e.as_object_mut().unwrap().extend(edit.as_object().unwrap().clone());
            let r = ws.run(json!({ "edits": [e.clone()] }));
            assert!(r.is_error && r.output.contains("a.py exists already (1 lines)") && r.output.contains("\"append\""), "{}", r.output);
            assert_eq!(ws.read("a.py"), "one\n");
            // Where there is nothing it makes the file, also over a blank one.
            ws.put("blank.py", "\n");
            for path in ["blank.py", "new.py"] {
                e["path"] = json!(path);
                assert!(!ws.run(json!({ "edits": [e.clone()] })).is_error);
                assert_eq!(ws.read(path), "all of it\n");
                fs::remove_file(ws.dir.join(path)).unwrap();
            }
        }
        // The same text again is no mistake.
        assert!(ws.run(json!({ "edits": [{ "path": "a.py", "action": "create", "new_text": "one\n" }] })).output.contains("nothing changed"));
        assert!(!ws.run(json!({ "edits": [{ "path": "a.py", "action": "append", "new_text": "two\n" }] })).is_error);
        assert_eq!(ws.read("a.py"), "one\ntwo\n");
    }

    #[test]
    fn shapes_of_other_tools() {
        let ws = Ws::new();
        ws.put("a.txt", "x x x\ny\n");
        // One path for the list, and every occurrence.
        let r = ws.run(json!({ "path": "a.txt", "edits": [{ "old_text": "x", "new_text": "z", "replace_all": true }, { "oldText": "", "old_string": "y", "new_string": "w" }] }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("a.txt"), "z z z\nw\n");
        // Grouped by file.
        let r = ws.run(json!({ "edits": [{ "path": "a.txt", "edits": [{ "old_text": "w", "new_text": "v" }] }] }));
        assert!(!r.is_error && ws.read("a.txt") == "z z z\nv\n", "{}", r.output);
        let all = |args: Value| paths(&args);
        assert_eq!(all(json!({ "path": "a", "edits": [{ "old_text": "x", "new_text": "y" }, { "path": "b", "action": "move", "new_path": "c" }, { "path": "d", "action": "what" }] })), ["a", "b", "c", "d"]);
        assert_eq!(all(json!({ "patch": "*** Begin Patch\n*** Update File: src/c.rs\n@@\n-a\n+b\n@@\n-c\n+d\n*** Add File: e.rs\n+x\n*** End Patch" })), ["src/c.rs", "e.rs"]);
        assert_eq!(all(json!({ "patch": "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n" })), ["x.rs"]);
        assert!(all(json!({})).is_empty());
    }

    #[test]
    fn what_fits_is_written_and_the_rest_is_reported() {
        let ws = Ws::new();
        ws.put("a.txt", "alpha\nbeta\ngamma\n");
        ws.put("b.txt", "1\n");
        let r = ws.run(json!({ "edits": [
            { "path": "b.txt", "action": "replace", "old_text": "1", "new_text": "2" },
            { "path": "a.txt", "action": "replace", "old_text": "alpha\nbeto\ngamma", "new_text": "x" },
            { "path": "missing.txt", "action": "replace", "old_text": "q", "new_text": "w" },
            { "path": "a.txt", "action": "replace", "old_text": "alpha", "new_text": "0\nalpha" },
            { "path": "new.txt", "action": "create", "new_text": "n\n" },
        ] }));
        assert!(r.is_error);
        assert_eq!((ws.read("b.txt").as_str(), ws.read("a.txt").as_str(), ws.read("new.txt").as_str()), ("2\n", "0\nalpha\nbeta\ngamma\n", "n\n"));
        assert!(r.output.starts_with("Error: 3 of 5 edits are in the files, edits 2 and 3 are not."), "{}", r.output);
        // The closest text with the line it has now.
        assert!(r.output.contains("edit 2 (a.txt): old_text not found") && r.output.contains("! 3| beta") && r.output.contains("edit 3 (missing.txt): File not found"), "{}", r.output);
        assert!(r.output.contains("Written:\n- updated b.txt (+1/-1)\n- updated a.txt (+1/-0)\n") && r.output.ends_with("Send only edits 2 and 3 again, corrected; do not repeat the others."), "{}", r.output);
        assert_eq!(r.file_edits.len(), 3, "what was written shows up as such");
        // Nothing fits: nothing is written, and it says so.
        let r = ws.run(json!({ "edits": [{ "path": "a.txt", "old_text": "no", "new_text": "x" }, { "path": "b.txt", "action": "what", "new_text": "x" }] }));
        assert!(r.output.contains("none of the 2 edits") && r.output.contains("no action 'what'") && r.file_edits.is_empty(), "{}", r.output);
        let r = ws.run(json!({ "dry_run": true, "edits": [{ "path": "b.txt", "old_text": "2", "new_text": "3" }, { "path": "b.txt", "old_text": "no", "new_text": "x" }] }));
        assert!(r.is_error && r.output.contains("dry run") && ws.read("b.txt") == "2\n" && r.file_edits.is_empty(), "{}", r.output);
    }

    #[test]
    fn deletes_and_moves_that_cannot_be_done_stop_nothing() {
        let ws = Ws::new();
        ws.put("a.txt", "a\n");
        ws.put("b.txt", "b\n");
        ws.put("c.txt", "c\n");
        let r = ws.run(json!({ "edits": [
            { "path": "gone.txt", "action": "delete" },
            { "path": "a.txt", "action": "move", "new_path": "b.txt" },
            { "path": "c.txt", "old_text": "k", "new_text": "C" },
            { "path": "c.txt", "action": "move", "new_path": "d.txt" },
            { "path": "c.txt", "old_text": "c", "new_text": "C" },
            { "path": "a.txt", "old_text": "a", "new_text": "A" },
        ] }));
        assert!(r.is_error && r.output.contains("edit 1 (gone.txt)") && r.output.contains("b.txt exists already"), "{}", r.output);
        assert!(r.output.contains("edit 3 (c.txt): old_text not found") && r.output.contains("(The file is d.txt now.)"), "{}", r.output);
        assert!(r.output.contains("edit 5 (c.txt): an earlier edit of this call moved c.txt to d.txt"), "{}", r.output);
        assert_eq!((ws.read("a.txt").as_str(), ws.read("b.txt").as_str(), ws.read("d.txt").as_str(), ws.dir.join("c.txt").exists()), ("A\n", "b\n", "c\n", false));
        // Moved on, swapped, moved and deleted: no content is lost on the way.
        fs::write(ws.dir.join("x.bin"), [0u8, 1]).unwrap();
        fs::write(ws.dir.join("y.bin"), [0u8, 2]).unwrap();
        let step = |from: &str, to: &str| json!({ "path": from, "action": "move", "new_path": to });
        let r = ws.run(json!({ "edits": [step("x.bin", "t.bin"), step("y.bin", "x.bin"), step("t.bin", "y.bin")] }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!((fs::read(ws.dir.join("x.bin")).unwrap(), fs::read(ws.dir.join("y.bin")).unwrap()), (vec![0u8, 2], vec![0u8, 1]));
        let r = ws.run(json!({ "edits": [step("x.bin", "z.bin"), { "path": "z.bin", "action": "delete" }] }));
        assert!(!r.is_error && r.output.contains("deleted x.bin") && !ws.dir.join("x.bin").exists(), "{}", r.output);
    }

    /// `CLAUDE.md` as a link to `AGENTS.md`: what is deleted or moved is the link, and
    /// the file it leads to stays. What is written into the link goes there.
    #[cfg(windows)]
    #[test]
    fn a_link_goes_without_the_file_it_leads_to() {
        use crate::coding::checkpoint;
        use std::os::windows::fs::symlink_file;
        let ws = Ws::new();
        let link = ws.dir.join("CLAUDE.md");
        let is_link = || link.is_symlink() && link.is_file();
        let run = |edits: Value| {
            ws.put("AGENTS.md", "rules\n");
            let _ = fs::remove_file(&link);
            symlink_file("AGENTS.md", &link).unwrap();
            let base = ws.dir.join("cp");
            let _ = fs::remove_dir_all(&base);
            let args = json!({ "edits": edits });
            checkpoint::save_in(&base, "t1", "x", &touched(&args, &ws.scope)).unwrap();
            let r = ws.run(args);
            assert!(!r.is_error, "{}", r.output);
            (r, base)
        };
        // (Each rewind makes a checkpoint that is named after the millisecond.)
        let back = |base: &Path| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            checkpoint::rewind_in(base, 0).unwrap();
        };
        if symlink_file("AGENTS.md", &link).is_err() {
            return; // (Only with Windows' developer mode, or as an administrator.)
        }
        let (r, base) = run(json!([{ "path": "CLAUDE.md", "action": "delete" }]));
        assert_eq!(r.output, "Patch applied:\n- deleted CLAUDE.md (it was a link; AGENTS.md, the file it led to, stays)");
        assert!(!link.is_symlink() && ws.read("AGENTS.md") == "rules\n");
        // `/rewind` brings the link back, and changes nothing that has been written since.
        ws.put("AGENTS.md", "newer\n");
        assert_eq!(checkpoint::rewind_in(&base, 0).unwrap().len(), 1);
        assert!(is_link() && ws.read("CLAUDE.md") == "newer\n" && ws.read("AGENTS.md") == "newer\n");
        // Moved: the text stands under the new name, with the link gone.
        let (r, base) = run(json!([{ "path": "CLAUDE.md", "action": "move", "new_path": "docs/RULES.md" }]));
        assert!(r.output.contains("- moved CLAUDE.md to docs/RULES.md (it was a link; AGENTS.md, the file it led to, stays)"), "{}", r.output);
        assert!(!link.is_symlink() && ws.read("AGENTS.md") == "rules\n" && ws.read("docs/RULES.md") == "rules\n" && !ws.dir.join("docs/RULES.md").is_symlink());
        checkpoint::rewind_in(&base, 0).unwrap();
        assert!(is_link() && !ws.dir.join("docs/RULES.md").exists());
        // A file of its own in its stead, also one with the same text: it is said, and
        // `/rewind` puts the link there again, or that file, without a word in the other,
        // which its owner has changed since.
        for text in ["own\n", "rules\n"] {
            let (r, base) = run(json!([{ "path": "CLAUDE.md", "action": "delete" }, { "path": "CLAUDE.md", "action": "create", "new_text": text }]));
            assert!(r.output.starts_with("Patch applied:\n- updated CLAUDE.md (+1/-0) (it was a link; AGENTS.md, the file it led to, stays)"), "{}", r.output);
            assert!(!link.is_symlink() && ws.read("CLAUDE.md") == text && ws.read("AGENTS.md") == "rules\n");
            ws.put("AGENTS.md", "newer\n");
            back(&base);
            assert!(is_link() && ws.read("AGENTS.md") == "newer\n");
            back(&base);
            assert!(!link.is_symlink() && ws.read("CLAUDE.md") == text && ws.read("AGENTS.md") == "newer\n");
        }
        // The file it led to under its name; another one, with that file left alone.
        let (r, base) = run(json!([{ "path": "CLAUDE.md", "action": "delete" }, { "path": "AGENTS.md", "action": "move", "new_path": "CLAUDE.md" }]));
        assert!(!r.output.contains("stays") && !link.is_symlink() && ws.read("CLAUDE.md") == "rules\n" && !ws.dir.join("AGENTS.md").exists(), "{}", r.output);
        checkpoint::rewind_in(&base, 0).unwrap();
        assert!(is_link() && ws.read("AGENTS.md") == "rules\n");
        ws.put("c.md", "c\n");
        let (r, _) = run(json!([{ "path": "CLAUDE.md", "action": "delete" }, { "path": "c.md", "action": "move", "new_path": "CLAUDE.md" }]));
        assert!(r.output.contains("- moved c.md to CLAUDE.md (it was a link; AGENTS.md, the file it led to, stays)"), "{}", r.output);
        assert!(!link.is_symlink() && ws.read("CLAUDE.md") == "c\n" && ws.read("AGENTS.md") == "rules\n");
        // Both of them, in either order; a move that cannot be done leaves the link alone.
        for names in [["AGENTS.md", "CLAUDE.md"], ["CLAUDE.md", "AGENTS.md"]] {
            let (r, base) = run(json!([{ "path": names[0], "action": "delete" }, { "path": names[1], "action": "delete" }]));
            assert!(!r.output.contains("stays") && !link.is_symlink() && !ws.dir.join("AGENTS.md").exists(), "{}", r.output);
            // Both come back, and go again: the link also when the file it leads to went first.
            back(&base);
            assert!(is_link() && ws.read("AGENTS.md") == "rules\n");
            back(&base);
            assert!(!link.is_symlink() && !ws.dir.join("AGENTS.md").exists());
        }
        run(json!([{ "path": "CLAUDE.md", "old_text": "rules", "new_text": "written through" }]));
        assert!(is_link() && ws.read("AGENTS.md") == "written through\n");
        ws.put("b.md", "b\n");
        assert!(ws.run(json!({ "edits": [{ "path": "CLAUDE.md", "action": "move", "new_path": "b.md" }] })).is_error);
        assert!(is_link() && ws.read("b.md") == "b\n");
        // What is written behind it goes through the link, and the checkpoint has that file;
        // behind a move that can be done it does not.
        for (to, through) in [("b.md", true), ("new.md", false)] {
            let args = json!({ "edits": [{ "path": "CLAUDE.md", "action": "move", "new_path": to }, { "path": "CLAUDE.md", "action": "append", "new_text": "more\n" }] });
            assert_eq!(touched(&args, &ws.scope).iter().any(|f| f.ends_with("AGENTS.md")), through, "{to}");
            ws.run(args);
            assert_eq!((is_link(), ws.read("AGENTS.md").contains("more")), (through, true), "{to}");
        }
        assert!(ws.read("CLAUDE.md") == "more\n" && ws.read("AGENTS.md") == "written through\nmore\n");
    }

    /// Whoever moves a file has not read it by that.
    #[test]
    fn a_file_that_was_moved_is_known_as_far_as_before() {
        let ws = Ws::new();
        let text: String = (1..=60).map(|i| format!("line {i}\n")).collect();
        let cx = FileCtx { scope: &ws.scope, reader: &ws.reader, call_id: "c", max_chars: 32_000 };
        for (from, to, read) in [("a.txt", "b.txt", false), ("c.txt", "d.txt", true)] {
            ws.put(from, &text);
            if read {
                super::super::files::read_file(&cx, &json!({ "path": from }));
            }
            assert!(!ws.run(json!({ "edits": [{ "path": from, "action": "move", "new_path": to }] })).is_error);
            let r = super::super::files::write_file(&cx, &json!({ "path": to, "content": "short\n" }));
            assert_eq!(r.is_error, !read, "{}", r.output);
        }
        // With another file under the old name in the same call: a new one, or one that
        // is moved there itself. Of each its own lines are known.
        ws.put("utils.py", &text);
        ws.put("v1.txt", &text);
        ws.put("v2.txt", &text.replace("line", "row"));
        for read in ["utils.py", "v2.txt"] {
            super::super::files::read_file(&cx, &json!({ "path": read }));
        }
        let step = |from: &str, to: &str| json!({ "path": from, "action": "move", "new_path": to });
        let r = ws.run(json!({ "edits": [
            step("utils.py", "core/utils.py"),
            { "path": "utils.py", "action": "create", "new_text": "from core.utils import *\n" },
            step("v2.txt", "v3.txt"),
            step("v1.txt", "v2.txt"),
        ] }));
        assert!(!r.is_error, "{}", r.output);
        for (name, known) in [("core/utils.py", true), ("utils.py", true), ("v3.txt", true), ("v2.txt", false)] {
            let r = super::super::files::write_file(&cx, &json!({ "path": name, "content": "short\n" }));
            assert_eq!(!r.is_error, known, "{name}: {}", r.output);
        }
    }

    /// What the agent itself has deleted or moved away is no news in the next turn;
    /// what somebody else does to the moved file is.
    #[test]
    fn what_a_patch_takes_away_nobody_else_has_changed() {
        let ws = Ws::new();
        let cx = FileCtx { scope: &ws.scope, reader: &ws.reader, call_id: "c", max_chars: 32_000 };
        for f in ["gone.txt", "old.txt", "anew.txt", "other.txt"] {
            ws.put(f, "one\ntwo\n");
            super::super::files::read_file(&cx, &json!({ "path": f }));
        }
        let r = ws.run(json!({ "edits": [
            { "path": "gone.txt", "action": "delete" },
            { "path": "old.txt", "action": "move", "new_path": "new.txt" },
            { "path": "anew.txt", "action": "move", "new_path": "kept.txt" },
            { "path": "anew.txt", "action": "create", "new_text": "three\n" },
        ] }));
        assert!(!r.is_error, "{}", r.output);
        assert!(file_state::changed_elsewhere(&ws.reader).is_empty());
        for f in ["new.txt", "anew.txt"] {
            ws.put(f, "by hand, and longer\n");
        }
        fs::remove_file(ws.dir.join("other.txt")).unwrap();
        let names: Vec<String> = file_state::changed_elsewhere(&ws.reader).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["anew.txt", "new.txt", "other.txt"]);
        // A dry run takes nothing away.
        assert!(!ws.run(json!({ "dry_run": true, "edits": [{ "path": "kept.txt", "action": "delete" }] })).is_error);
        ws.put("kept.txt", "by hand, and longer\n");
        assert_eq!(file_state::changed_elsewhere(&ws.reader).len(), 1);
    }

    /// A row that one edit takes out and another one puts in, or a copy of one: the
    /// byte that is shown as `�` stays the one it was.
    #[test]
    fn a_row_that_moves_keeps_its_broken_byte() {
        let ws = Ws::new();
        let (man, gia, buoi) = ("Mận;5\n".as_bytes(), b"gi\xE1;10\n".as_slice(), "Bưởi;9\n".as_bytes());
        let file = |rows: &[&[u8]]| ["Tên hàng;Đơn giá\n".as_bytes(), rows.concat().as_slice()].concat();
        let patch = |hunks: &str| json!({ "patch": format!("*** Begin Patch\n*** Update File: so.csv\n{hunks}\n*** End Patch") });
        let cases: [(Value, Vec<u8>); 6] = [
            (patch("@@\n-gi\u{fffd};10\n@@\n Bưởi;9\n+gi\u{fffd};10"), file(&[man, buoi, gia])),
            // Behind the @@ line, with nothing around it.
            (patch("@@\n-gi\u{fffd};10\n@@ Tên hàng;Đơn giá\n+gi\u{fffd};10"), file(&[gia, man, buoi])),
            (json!({ "path": "so.csv", "edits": [{ "old_text": "gi\u{fffd};10\n", "new_text": "" }, { "old_text": "Bưởi;9", "new_text": "Bưởi;9\ngi\u{fffd};10" }] }), file(&[man, buoi, gia])),
            // With another price; a copy, with the row still there.
            (patch("@@\n-gi\u{fffd};10\n@@\n Bưởi;9\n+gi\u{fffd};12"), file(&[man, buoi, b"gi\xE1;12\n"])),
            (patch("@@\n Bưởi;9\n+gi\u{fffd};10"), file(&[man, gia, buoi, gia])),
            // Rows without such a byte move as ever.
            (patch("@@\n-Mận;5\n@@\n Bưởi;9\n+Mận;5"), file(&[gia, buoi, man])),
        ];
        for (args, want) in cases {
            fs::write(ws.dir.join("so.csv"), file(&[man, gia, buoi])).unwrap();
            let r = ws.run(args.clone());
            assert!(!r.is_error && !r.output.contains("could not be matched"), "{args}: {}", r.output);
            assert_eq!(fs::read(ws.dir.join("so.csv")).unwrap(), want, "{args}");
        }
        // Beside a row whose word only looks the same: by `edits`, by a hunk with that row
        // around it, and in the stead of a third one. And a price that is changed to the
        // one of another row is no move.
        let (ban, other) = (b"B\xE1n;10\n".as_slice(), b"B\xE0n;7\n".as_slice());
        let one = |old: &str, new: &str| json!({ "path": "so.csv", "old_text": old, "new_text": new });
        let cases: [(Value, Vec<u8>, Vec<u8>); 4] = [
            (json!({ "edits": [one("B\u{fffd}n;10\n", ""), one("Bưởi;9", "Bưởi;9\nB\u{fffd}n;10")] }), file(&[ban, other, buoi]), file(&[other, buoi, ban])),
            (patch("@@\n-B\u{fffd}n;10\n@@\n B\u{fffd}n;7\n+B\u{fffd}n;10"), file(&[ban, buoi, other]), file(&[buoi, other, ban])),
            (patch("@@\n-B\u{fffd}n;10\n@@\n B\u{fffd}n;7\n-gi\u{fffd};10\n+B\u{fffd}n;10"), file(&[ban, other, gia]), file(&[other, ban])),
            (json!({ "edits": [one("B\u{fffd}n;10", "B\u{fffd}n;7")] }), file(&[ban, other, buoi]), file(&[b"B\xE1n;7\n", other, buoi])),
        ];
        for (args, was, want) in cases {
            fs::write(ws.dir.join("so.csv"), was).unwrap();
            let r = ws.run(args.clone());
            assert!(!r.is_error && !r.output.contains("could not be matched"), "{args}: {}", r.output);
            assert_eq!(fs::read(ws.dir.join("so.csv")).unwrap(), want, "{args}");
        }
        // One that no row looks like is said, and the sign written.
        fs::write(ws.dir.join("so.csv"), file(&[gia, buoi, man])).unwrap();
        let r = ws.run(patch("@@\n Bưởi;9\n+m\u{fffd}i;1"));
        assert!(!r.is_error && r.output.contains("1 \u{fffd} in your text could not be matched"), "{}", r.output);
        assert_eq!(fs::read(ws.dir.join("so.csv")).unwrap(), file(&[gia, buoi, "m\u{fffd}i;1\n".as_bytes(), man]));
    }

    /// A file that cannot be written: it stays whole, so does what was to be
    /// moved there, and the other files are written.
    #[test]
    fn a_file_that_cannot_be_written_stops_only_itself() {
        let ws = Ws::new();
        ws.put("a.txt", "a\n");
        ws.put("locked.txt", "l\n");
        ws.put("m.txt", "m\n");
        ws.put("plain", "a file, not a folder");
        let mut rights = fs::metadata(ws.dir.join("locked.txt")).unwrap().permissions();
        rights.set_readonly(true);
        fs::set_permissions(ws.dir.join("locked.txt"), rights.clone()).unwrap();
        let r = ws.run(json!({ "edits": [
            { "path": "locked.txt", "old_text": "l", "new_text": "L" },
            { "path": "a.txt", "old_text": "a", "new_text": "A" },
            { "path": "m.txt", "action": "move", "new_path": "plain/m.txt" },
        ] }));
        assert!(r.is_error && r.output.contains("edit 1 (locked.txt): it could not be written") && r.output.contains("The file is as it was") && r.output.contains("edits 1 and 3 are not"), "{}", r.output);
        assert_eq!((ws.read("a.txt").as_str(), ws.read("locked.txt").as_str(), ws.read("m.txt").as_str()), ("A\n", "l\n", "m\n"));
        #[allow(clippy::permissions_set_readonly_false)]
        rights.set_readonly(false);
        fs::set_permissions(ws.dir.join("locked.txt"), rights).unwrap();
    }

    /// The same for files another program holds: none of them is taken for a
    /// new one, and none is lost on the way.
    #[cfg(windows)]
    #[test]
    fn files_somebody_holds_stay_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let ws = Ws::new();
        for f in ["reads.txt", "shut.txt", "old.txt", "a.txt"] {
            ws.put(f, "một\nhai\n");
        }
        // One may be read meanwhile, the other may not.
        let (reads, shut) = (fs::File::open(ws.dir.join("reads.txt")).unwrap(), fs::File::open(ws.dir.join("shut.txt")).unwrap());
        reads.lock_shared().unwrap();
        shut.lock().unwrap();
        let r = ws.run(json!({ "edits": [
            { "path": "reads.txt", "old_text": "hai", "new_text": "hai\nba" },
            { "path": "shut.txt", "action": "create", "new_text": "mới\n" },
            { "path": "a.txt", "old_text": "hai", "new_text": "2" },
            { "path": "old.txt", "action": "move", "new_path": "shut.txt" },
        ] }));
        drop((reads, shut));
        assert!(r.is_error && r.output.contains("edits 1, 2 and 4 are not") && r.output.contains("edit 1 (reads.txt): it could not be written: another program has the file open") && r.output.contains("shut.txt: another program has the file open"), "{}", r.output);
        assert_eq!((ws.read("reads.txt").as_str(), ws.read("shut.txt").as_str(), ws.read("old.txt").as_str(), ws.read("a.txt").as_str()), ("một\nhai\n", "một\nhai\n", "một\nhai\n", "một\n2\n"));
        // What cannot leave its old place is not in the new one either.
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(ws.dir.join("old.txt")).unwrap();
        let r = ws.run(json!({ "edits": [{ "path": "old.txt", "action": "move", "new_path": "new.txt" }] }));
        drop(held);
        assert!(r.is_error && ws.read("old.txt") == "một\nhai\n" && !ws.dir.join("new.txt").exists(), "{}", r.output);
    }

    #[test]
    fn hunks_that_fit_are_written() {
        let ws = Ws::new();
        ws.put("a.txt", "1\n2\n3\n4\n5\n6\n");
        let r = ws.run(json!({ "patch": "*** Begin Patch\n*** Update File: a.txt\n@@\n-1\n+one\n@@\n-nine\n+9\n@@\n-6\n+six\n*** End Patch" }));
        assert!(r.is_error && r.output.contains("2 of 3 edits are in the files, edit 2 is not") && ws.read("a.txt") == "one\n2\n3\n4\n5\nsix\n", "{}", r.output);
        // Which of two equal places is meant is not guessed once the order is broken.
        ws.put("b.txt", "x\n-\nx\n");
        let r = ws.run(json!({ "patch": "*** Begin Patch\n*** Update File: b.txt\n@@\n-gone\n+here\n@@\n-x\n+y\n*** End Patch" }));
        assert!(r.is_error && ws.read("b.txt") == "x\n-\nx\n" && r.output.contains("did not fit"), "{}", r.output);
    }

    #[test]
    fn loose_matches_and_changed_files_are_shown() {
        let ws = Ws::new();
        ws.put("a.py", "def f():\n    one()\n    two()\n\nend = 1\n");
        let r = ws.run(json!({ "edits": [
            { "path": "a.py", "old_text": "  one()\n  two()", "new_text": "  one()\n  2()" },
            { "path": "a.py", "old_text": "def f():\n", "new_text": "import x\n\ndef f():\n" },
        ] }));
        assert!(r.output.contains("different indentation") && r.output.contains("4|     one()\n5|     2()"), "with the lines they have in the end: {}", r.output);
        assert!(r.output.contains("moved by +2"), "{}", r.output);
        fs::write(ws.dir.join("a.py"), "end = 1\nother = 2\n").unwrap();
        let r = ws.run(json!({ "edits": [{ "path": "a.py", "old_text": "end = 1", "new_text": "end = 2" }] }));
        assert!(r.output.contains("changed on disk") && r.output.contains("1| end = 2\n2| other = 2"), "{}", r.output);
        let r = ws.run(json!({ "edits": [{ "path": "a.py", "old_text": "end = 2", "new_text": "end = 3" }] }));
        assert_eq!(r.output, "Patch applied:\n- updated a.py (+1/-1)");
    }

    #[test]
    fn deletes_moves_and_keeps_encodings() {
        let ws = Ws::new();
        fs::write(ws.dir.join("u16.txt"), text_file::encode("chào\r\nbạn\r\n", Encoding::Utf16Le).unwrap()).unwrap();
        fs::write(ws.dir.join("old.bin"), [0u8, 1, 2, 3]).unwrap();
        ws.put("gone.txt", "bye");
        let r = ws.run(json!({ "edits": [
            { "path": "u16.txt", "action": "replace", "old_text": "bạn", "new_text": "các bạn" },
            { "path": "gone.txt", "action": "delete" },
            { "path": "old.bin", "action": "move", "new_path": "dir/new.bin" },
            { "path": "u16.txt", "action": "move", "new_path": "greeting.txt" },
        ] }));
        assert!(!r.is_error, "{}", r.output);
        assert!(!ws.dir.join("gone.txt").exists() && !ws.dir.join("old.bin").exists() && !ws.dir.join("u16.txt").exists());
        assert_eq!(fs::read(ws.dir.join("dir/new.bin")).unwrap(), [0u8, 1, 2, 3]);
        assert_eq!(fs::read(ws.dir.join("greeting.txt")).unwrap(), text_file::encode("chào\r\ncác bạn\r\n", Encoding::Utf16Le).unwrap());
        assert!(r.output.contains("moved u16.txt to greeting.txt (+1/-1)") && r.output.contains("deleted gone.txt"), "{}", r.output);
        let t = touched(&json!({ "edits": [{ "path": "a", "action": "move", "new_path": "b" }, { "path": "c", "action": "delete" }] }), &ws.scope);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn reads_the_patch_envelope() {
        let ws = Ws::new();
        ws.put("src.py", "class A:\n    def run(self):\n        return 1\n\nclass B:\n    def run(self):\n        return 1\n");
        ws.put("old.txt", "x\n");
        let patch = "*** Begin Patch\n*** Update File: src.py\n@@ class B:\n     def run(self):\n-        return 1\n+        return 2\n*** Add File: new.txt\n+hello\n+\n+world\n*** Delete File: old.txt\n*** End Patch";
        let r = ws.run(json!({ "patch": patch }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("src.py"), "class A:\n    def run(self):\n        return 1\n\nclass B:\n    def run(self):\n        return 2\n");
        assert_eq!(ws.read("new.txt"), "hello\n\nworld\n");
        assert!(!ws.dir.join("old.txt").exists());
        let cmd = format!("apply_patch <<'EOF'\n{patch}\nEOF");
        let whole = |dir: Option<&str>, rest: &str| Some(InCommand { patch: patch.into(), dir: dir.map(str::to_string), rest: rest.into() });
        assert_eq!(in_command(&cmd), whole(None, ""));
        assert_eq!(in_command(&format!("cd 'my app' && {cmd}")), whole(Some("my app"), ""));
        assert_eq!(in_command(&format!("{cmd}\ncargo test")), whole(None, "cargo test"));
        assert_eq!(in_command(&format!("apply_patch <<EOF && cargo test\n{patch}\nEOF\n")), whole(None, "&& cargo test"));
        assert_eq!(in_command(&format!("apply_patch @'\n{patch}\n'@")), whole(None, ""));
        assert_eq!(in_command(&format!("apply_patch \"{patch}\"")), whole(None, ""));
        assert_eq!(in_command("apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: a\n+x\nEOF\n").unwrap().patch, "*** Begin Patch\n*** Add File: a\n+x");
        // The patch's own last line as the word that ends it.
        for tail in ["", "\n*** End Patch\n"] {
            assert_eq!(in_command(&format!("apply_patch <<'*** End Patch'\n*** Begin Patch\n*** Add File: x\n+x\n*** End Patch{tail}")).unwrap().rest, "");
        }
        assert!(in_command("apply_patch *** End Patch *** Begin Patch").is_some_and(|p| p.patch == "*** Begin Patch"));
        assert!(in_command("echo '*** Begin Patch'").is_none() && in_command(&format!("apply_patches <<'EOF'\n{patch}\nEOF")).is_none());
        // Seen from another folder.
        fs::create_dir_all(ws.dir.join("sub")).unwrap();
        let r = ws.run(json!({ "patch": "*** Begin Patch\n*** Add File: deep/a.txt\n+x\n*** End Patch", "working_dir": "sub" }));
        assert!(!r.is_error && ws.read("sub/deep/a.txt") == "x\n", "{}", r.output);
        let moved = touched(&json!({ "patch": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** End Patch", "working_dir": "sub" }), &ws.scope);
        assert!(moved.len() == 2 && moved.iter().all(|p| p.parent().unwrap().ends_with("sub")), "checkpoints see the same files: {moved:?}");
        if cfg!(windows) {
            assert_eq!(paths(&json!({ "patch": "*** Begin Patch\n*** Delete File: /d/x.txt\n*** End Patch", "working_dir": "/c/app" })), ["D:/x.txt"], "a full path stays one");
        }
        // A rename with a change.
        let r = ws.run(json!({ "patch": "*** Begin Patch\n*** Update File: new.txt\n*** Move to: hi.txt\n@@\n-hello\n+hi\n*** End Patch" }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("hi.txt"), "hi\n\nworld\n");
    }

    const TWINS: &str = "class A:\n    def run(self):\n        return 1\n\nclass Base:\n    x = 1\n\nclass B:\n    def run(self):\n        return 1\n\nclass C:\n    def run(self):\n        return 1\n";

    fn update(ws: &Ws, text: &str, hunks: &str) -> Result<(String, String), String> {
        ws.put("t.py", text);
        let r = ws.run(json!({ "patch": format!("*** Begin Patch\n*** Update File: t.py\n{hunks}\n*** End Patch") }));
        if r.is_error {
            assert_eq!(ws.read("t.py"), text, "nothing is written");
            return Err(r.output);
        }
        Ok((ws.read("t.py"), r.output))
    }

    #[test]
    fn the_lines_behind_at_signs_name_the_place() {
        let ws = Ws::new();
        let in_b = TWINS.replacen("class B:\n    def run(self):\n        return 1", "class B:\n    def run(self):\n        return 2", 1);
        let change = "-        return 1\n+        return 2";
        for head in ["@@ class B:\n@@     def run(self):", "@@ class B:\n\n@@ def run(self):\n     def run(self):", "@@ class B", "@@ class B: @@"] {
            let (text, said) = update(&ws, TWINS, &format!("{head}\n{change}")).unwrap();
            assert_eq!(text, in_b, "{head}");
            assert!(!said.contains("the same text"), "{said}");
        }
        // One name for three places: done, but not without a word.
        let (text, said) = update(&ws, TWINS, &format!("@@ def run(self):\n{change}")).unwrap();
        assert!(text.starts_with("class A:\n    def run(self):\n        return 2") && said.contains("line 3: the same text is also at line 10, 14"), "{said}");
        assert!(update(&ws, TWINS, &format!("@@\n{change}")).unwrap().1.contains("the same text is also at line"));
        // The end of the file is a place, too.
        let (text, said) = update(&ws, TWINS, &format!("@@\n{change}\n*** End of File")).unwrap();
        assert!(text.ends_with("class C:\n    def run(self):\n        return 2\n") && text.matches("return 2").count() == 1 && !said.contains("same text"), "{said}");
    }

    #[test]
    fn a_line_that_is_not_there_is_no_place() {
        let ws = Ws::new();
        let text = "def setup(self):\n    a = 1\n\ndef other():\n    b = 1\n    b = 1\n";
        let e = update(&ws, text, "@@ def setup():\n+    c = 3").unwrap_err();
        assert!(e.contains("`def setup():` that @@ names is not in t.py") && e.contains("The closest is line 1: `def setup(self):`"), "{e}");
        // With old text it is enough when that stands at one place only.
        let (now, said) = update(&ws, text, "@@ def setup():\n-    a = 1\n+    a = 2").unwrap();
        assert!(now.contains("a = 2") && said.contains("is not in t.py") && said.contains("one place only"), "{said}");
        let e = update(&ws, text, "@@ def setup():\n-    b = 1\n+    b = 2").unwrap_err();
        assert!(e.contains("is not in t.py") && e.contains("appears 2 times"), "{e}");
        // New lines alone need a line that is there once.
        let e = update(&ws, TWINS, "@@ def run(self):\n+        pass").unwrap_err();
        assert!(e.contains("more than one line like `def run(self):` (lines 2, 9, 13)"), "{e}");
        let (now, _) = update(&ws, TWINS, "@@ class B:\n@@ def run(self):\n+        pass").unwrap();
        assert!(now.contains("class B:\n    def run(self):\n        pass\n        return 1"));
        let (now, _) = update(&ws, "a\n- b\nc\n", "@@ - b\n+new").unwrap();
        assert_eq!(now, "a\n- b\nnew\nc\n");
    }

    #[test]
    fn hunks_in_one_function_and_out_of_order() {
        let ws = Ws::new();
        let text = "def f():\n    x = 1\n    y = 1\n    x = 1\n\ndef g():\n    x = 1\n";
        // The second one names the same function, which is above by now.
        let (now, _) = update(&ws, text, "@@ def f():\n-    y = 1\n+    y = 2\n@@ def f():\n-    x = 1\n+    x = 2").unwrap();
        assert_eq!(now, "def f():\n    x = 1\n    y = 2\n    x = 2\n\ndef g():\n    x = 1\n");
        let (now, _) = update(&ws, text, "@@ def f():\n+    a = 1\n@@ def f():\n+    b = 1").unwrap();
        assert!(now.starts_with("def f():\n    a = 1\n    b = 1\n    x = 1\n"), "{now}");
        let (now, _) = update(&ws, text, "@@ def g():\n-    x = 1\n+    x = 3\n@@ def f():\n-    x = 1\n+    x = 2").unwrap();
        assert_eq!(now, "def f():\n    x = 2\n    y = 1\n    x = 1\n\ndef g():\n    x = 3\n");
        let (now, _) = update(&ws, TWINS, "@@ class B:\n@@ def run(self):\n-        return 1\n+        return 2\n@@ def run(self):\n-        return 1\n+        return 3").unwrap();
        assert!(now.ends_with("class C:\n    def run(self):\n        return 3\n") && now.starts_with("class A:\n    def run(self):\n        return 1\n"), "{now}");
    }

    #[test]
    fn line_numbers_of_a_diff_choose_between_twins() {
        let ws = Ws::new();
        ws.put("t.py", TWINS);
        // Git names the class that stands above, here wrongly cut; the numbers are right.
        let r = ws.run(json!({ "patch": "--- a/t.py\n+++ b/t.py\n@@ -1,3 +1,4 @@\n class A:\n+    a = 1\n     def run(self):\n         return 1\n@@ -9,2 +10,2 @@ class Bas\n     def run(self):\n-        return 1\n+        return 2\n" }));
        assert!(!r.is_error && !r.output.contains("same text"), "{}", r.output);
        let now = ws.read("t.py");
        assert!(now.contains("class B:\n    def run(self):\n        return 2") && now.matches("return 2").count() == 1, "{now}");
        // Without context (-U0) they are all there is.
        ws.put("t.py", "1\n2\n3\n4\n");
        let r = ws.run(json!({ "patch": "--- a/t.py\n+++ b/t.py\n@@ -1,0 +2 @@\n+1a\n@@ -3,0 +5,2 @@\n+3a\n+3b\n" }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("t.py"), "1\n1a\n2\n3\n3a\n3b\n4\n");
    }

    #[test]
    fn reads_a_unified_diff() {
        let ws = Ws::new();
        ws.put("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
        let diff = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n 1\n-2\n+two\n 3\n@@ -7,3 +7,4 @@\n 7\n 8\n+8.5\n 9\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+new\n";
        let r = ws.run(json!({ "patch": diff }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("a.txt"), "1\ntwo\n3\n4\n5\n6\n7\n8\n8.5\n9\n");
        assert_eq!(ws.read("n.txt"), "new\n");
    }

    /// A unified diff from one text to another, with so many lines around.
    fn unified(old: &[&str], new: &[&str], around: usize) -> String {
        let ops = edit_match::line_ops(old, new);
        let mut out = String::from("--- a/t.txt\n+++ b/t.txt\n");
        let changes: Vec<usize> = (0..ops.len()).filter(|i| ops[*i].0 != ' ').collect();
        let mut i = 0;
        while i < changes.len() {
            let mut last = i;
            while last + 1 < changes.len() && changes[last + 1] - changes[last] <= 2 * around + usize::from(around == 0) {
                last += 1;
            }
            let (from, to) = (changes[i].saturating_sub(around), (changes[last] + around + 1).min(ops.len()));
            let count = |r: &[(char, &str)], not: char| r.iter().filter(|o| o.0 != not).count();
            let part = &ops[from..to];
            let (o, n) = (count(part, '+'), count(part, '-'));
            let (a, b) = (count(&ops[..from], '+') + usize::from(o > 0), count(&ops[..from], '-') + usize::from(n > 0));
            out.push_str(&format!("@@ -{a},{o} +{b},{n} @@\n"));
            part.iter().for_each(|(op, l)| out.push_str(&format!("{op}{l}\n")));
            i = last + 1;
        }
        out
    }

    /// Diffs of random texts, among them lines that are a part of others, and
    /// empty ones.
    #[test]
    fn a_diff_makes_the_new_text_whatever_it_changes() {
        let ws = Ws::new();
        let mut seed = 7u64;
        let mut dice = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        const LINES: &[&str] = &["import os", "import os.path", "", "x", "    x", "    x = 1", "}", "", "| A | 5% |", "tháng 1"];
        for round in 0..600 {
            let old: Vec<&str> = (0..dice(12) + 1).map(|_| LINES[dice(10) as usize]).collect();
            let mut new = old.clone();
            for _ in 0..dice(3) + 1 {
                let at = dice(new.len() as u64 + 1) as usize;
                match dice(3) {
                    0 if at < new.len() => {
                        new.remove(at);
                    }
                    1 if at < new.len() => new[at] = LINES[dice(10) as usize],
                    _ => new.insert(at, LINES[dice(10) as usize]),
                }
            }
            if new == old || new.is_empty() {
                continue;
            }
            let eol = if round % 2 == 0 { "\n" } else { "\r\n" };
            let text = |lines: &[&str]| lines.iter().map(|l| format!("{l}{eol}")).collect::<String>();
            let diff = unified(&old, &new, [0, 1, 3][round % 3]);
            ws.put("t.txt", &text(&old));
            let r = ws.run(json!({ "patch": diff }));
            assert!(!r.is_error, "{old:?}\n{diff}\n{}", r.output);
            // (A file that had no line break at all gets the usual one.)
            assert_eq!(ws.read("t.txt"), text(&new), "{old:?}\n{diff}");
        }
    }

    #[test]
    fn lines_that_go_leave_no_empty_line() {
        let ws = Ws::new();
        let table = "| Thuế | Mức |\n|---|---|\n| A | 5% |\n| B | 10% |\n| C | 8% |\n";
        assert_eq!(update(&ws, table, "@@\n-| B | 10% |").unwrap().0, table.replace("| B | 10% |\n", ""));
        let code = "import os.path\nimport os\nimport re\n\ndef main():\n    print(a)\n    print(b)\n";
        assert_eq!(update(&ws, code, "@@\n-import os").unwrap().0, code.replace("import os\n", ""));
        assert_eq!(update(&ws, code, "@@ def main():\n-    print(a)").unwrap().0, code.replace("    print(a)\n", ""));
        // The next change begins right where the lines were.
        assert_eq!(update(&ws, code, "@@\n-import os\n@@\n-import re\n+import sys\n@@\n-    print(a)\n@@\n-    print(b)\n+    pass").unwrap().0, "import os.path\nimport sys\n\ndef main():\n    pass\n");
        // An empty line in its place, and empty lines that go.
        assert_eq!(update(&ws, code, "@@\n-import re\n+").unwrap().0, code.replace("import re\n", "\n"));
        assert_eq!(update(&ws, code, "@@ import re\n-").unwrap().0, code.replace("re\n\n", "re\n"));
        let e = update(&ws, code, "@@\n-").unwrap_err();
        assert!(e.contains("takes only empty lines out of t.py") && e.contains("above and below"), "{e}");
        // What moved is told by the right number.
        ws.put("t.py", code);
        let r = ws.run(json!({ "edits": [{ "path": "t.py", "old_text": "import re", "new_text": "" }] }));
        assert!(ws.read("t.py") == code.replace("import re\n", "") && r.output.contains("from 4 on moved by -1"), "{}", r.output);
    }

    #[test]
    fn unchanged_lines_without_their_blank_are_taken_as_they_stand() {
        let ws = Ws::new();
        let py = "def f(self):\n        x = 1\n        y = 2\n";
        for hunk in ["@@ def f(self):\n        x = 1\n+        z = 3\n        y = 2", "@@\n+        z = 3\n        y = 2", "@@\n def f(self):\n         x = 1\n+        z = 3\n         y = 2"] {
            let (now, said) = update(&ws, py, hunk).unwrap();
            assert_eq!(now, "def f(self):\n        x = 1\n        z = 3\n        y = 2\n", "{hunk}");
            assert!(!said.contains("indentation"), "{said}");
        }
        let (now, _) = update(&ws, "f() {\n  const x = 1;\n  return x;\n}\n", "@@\n  const x = 1;\n+  const y = 2;\n-  return x;\n+  return x + y;\n}").unwrap();
        assert_eq!(now, "f() {\n  const x = 1;\n  const y = 2;\n  return x + y;\n}\n");
        let (now, _) = update(&ws, "app:\n    image: a\n    ports: 1\n", "@@\n    image: a\n+    env: b\n    ports: 1").unwrap();
        assert_eq!(now, "app:\n    image: a\n    env: b\n    ports: 1\n");
        // With its blank, and with other indentation, it is as it was.
        let (now, _) = update(&ws, py, "@@\n         x = 1\n-        y = 2\n+        y = 3").unwrap();
        assert_eq!(now, py.replace("y = 2", "y = 3"));
        let (now, said) = update(&ws, py, "@@\n     x = 1\n-    y = 2\n+    y = 3").unwrap();
        assert!(now == py.replace("y = 2", "y = 3") && said.contains("indentation"), "{said}");
    }

    #[test]
    fn what_git_says_outside_of_the_lines_is_done_or_told() {
        let ws = Ws::new();
        ws.put("old.txt", "x\n");
        ws.put("t.py", "a\n");
        ws.put("gone.py", "");
        ws.put("run.sh", "x\n");
        ws.put("a b.txt", "1\n");
        let change = "diff --git a/t.py b/t.py\nindex 1..2 100644\n--- a/t.py\n+++ b/t.py\n@@ -1 +1 @@\n-a\n+b\n";
        let diff = format!(
            "diff --git a/old.txt b/dir/new.txt\nsimilarity index 100%\nrename from old.txt\nrename to dir/new.txt\n\
             diff --git a/pkg/__init__.py b/pkg/__init__.py\nnew file mode 100644\nindex 0000000..e69de29\n{change}\
             diff --git a/gone.py b/gone.py\ndeleted file mode 100644\nindex e69de29..0000000\n\
             diff --git a/a b.txt b/a b.txt\n@@ -1 +1 @@\n-1\n+2\n"
        );
        let r = ws.run(json!({ "patch": diff }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!((ws.read("dir/new.txt").as_str(), ws.read("pkg/__init__.py").as_str(), ws.read("t.py").as_str(), ws.read("a b.txt").as_str()), ("x\n", "", "b\n", "2\n"));
        assert!(!ws.dir.join("old.txt").exists() && !ws.dir.join("gone.py").exists());
        for said in ["moved old.txt to dir/new.txt", "created pkg/__init__.py", "deleted gone.py", "updated t.py (+1/-1)"] {
            assert!(r.output.contains(said), "{said}: {}", r.output);
        }
        // Only a rename.
        assert!(!ws.run(json!({ "patch": "diff --git a/dir/new.txt b/n.txt\nsimilarity index 100%\nrename from dir/new.txt\nrename to n.txt\n" })).is_error && ws.dir.join("n.txt").exists());
        // What it cannot do is said, and the rest is done.
        ws.put("t.py", "a\n");
        let r = ws.run(json!({ "patch": format!(
            "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n\
             diff --git a/i.png b/i.png\nindex 1..2 100644\nBinary files a/i.png and b/i.png differ\n\
             diff --git a/n.txt b/m.txt\nsimilarity index 90%\ncopy from n.txt\ncopy to m.txt\n--- a/n.txt\n+++ b/m.txt\n@@ -1 +1 @@\n-x\n+y\n{change}"
        ) }));
        assert!(r.is_error && r.output.contains("1 of 4 edits are in the files, edits 1, 2 and 3 are not"), "{}", r.output);
        for said in ["(run.sh): only its mode changes", "(i.png): it is a binary file", "(m.txt): it is a copy of n.txt"] {
            assert!(r.output.contains(said), "{said}: {}", r.output);
        }
        assert_eq!((ws.read("n.txt").as_str(), ws.read("t.py").as_str(), ws.dir.join("m.txt").exists()), ("x\n", "b\n", false));
        assert_eq!(paths(&json!({ "patch": "diff --git a/x b/y\nrename from x\nrename to y\n" })), ["x", "y"], "the rules see both names");
    }

    #[cfg(windows)]
    #[test]
    fn names_that_are_none_and_names_from_a_mac() {
        use unicode_normalization::UnicodeNormalization;
        let ws = Ws::new();
        let r = ws.run(json!({ "edits": [{ "path": "note: one.md", "action": "create", "new_text": "x\n" }, { "path": "aux.md", "action": "create", "new_text": "x\n" }, { "path": "a.md", "action": "create", "new_text": "x\n" }, { "path": "a.md", "action": "move", "new_path": "bb:c.md" }] }));
        assert!(r.is_error && r.output.contains("\"note - one.md\"") && r.output.contains("\"_aux.md\"") && r.output.contains("\"bb-c.md\"") && r.output.contains("created a.md"), "{}", r.output);
        assert_eq!(fs::read_dir(&ws.dir).unwrap().count(), 1, "no empty file either");
        let mac: String = "tài liệu.txt".nfd().collect();
        ws.put(&mac, &"tiếng Việt ổn\n".nfd().collect::<String>());
        let args = json!({ "patch": "*** Begin Patch\n*** Update File: tài liệu.txt\n@@\n-tiếng Việt ổn\n+tiếng Việt tốt\n*** End Patch" });
        assert!(touched(&args, &ws.scope)[0].exists(), "the checkpoint keeps that file");
        let r = ws.run(args);
        assert!(!r.is_error && ws.read(&mac).nfc().eq("tiếng Việt tốt\n".chars()), "{}", r.output);
    }

    #[test]
    fn odd_arguments_and_placeholders() {
        let ws = Ws::new();
        ws.put("a.txt", "fn a() {\n    1\n}\n");
        let r = ws.run(json!({ "path": "a.txt", "old_string": "    1", "new_string": "    2" }));
        assert!(!r.is_error, "{}", r.output);
        let r = ws.run(json!({ "edits": "[{\"path\":\"a.txt\",\"action\":\"replace\",\"old_text\":\"    2\",\"new_text\":\"    3\"}]" }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("a.txt"), "fn a() {\n    3\n}\n");
        let r = ws.run(json!({ "edits": [{ "path": "a.txt", "action": "replace", "old_text": "fn a() {\n    3\n}", "new_text": "fn a() {\n    // ... existing code ...\n    4\n}" }] }));
        assert!(r.is_error && r.output.contains("placeholder"), "{}", r.output);
        let r = ws.run(json!({ "edits": [{ "path": "../x", "action": "add", "new_text": "x" }] }));
        assert!(r.is_error);
        let r = ws.run(json!({ "patch": "just words" }));
        assert!(r.is_error && r.output.contains("*** Begin Patch"), "{}", r.output);
        let r = ws.run(json!({ "dry_run": true, "edits": [{ "path": "a.txt", "action": "delete" }] }));
        assert!(!r.is_error && ws.dir.join("a.txt").exists());
    }
}
