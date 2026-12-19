//! `apply_patch`: changes to one or more files as a single step. Every edit is
//! tried on a copy first; only when all of them fit is anything written, and
//! when writing fails half-way the files already written are put back.
//!
//! Two forms are read: the `edits` list of the schema, and patch text in the
//! envelope GPT models are trained on (`*** Begin Patch`, `*** Update File: …`,
//! `@@`, ` `/`-`/`+` lines) or as a unified diff.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::edit_match::{self, edit_text, Pick};
use super::files::{file_edit, FileCtx};
use super::text_file::{self, Encoding};
use super::{err, file_state, ok, ToolExecutionResult};
use crate::state::WorkspaceScope;
use crate::workspaces::{clean_win_path, resolve_scoped_path};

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

#[derive(Debug, Clone, PartialEq)]
struct Hunk {
    spot: Spot,
    old: String,
    new: String,
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Replace { old: String, new: String },
    /// Creates the file, or appends to it.
    Add(String),
    /// Creates the file (patch text: `*** Add File`).
    Create(String),
    Hunks(Vec<Hunk>),
    Delete,
    Move(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Step {
    path: String,
    action: Action,
}

fn field<'a>(v: &'a Value, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|n| v.get(*n).and_then(Value::as_str))
}

// ----------------------------------------------------------------- reading

fn steps_from_edits(edits: &Value) -> Result<Vec<Step>, String> {
    let parsed;
    let list = match edits {
        Value::Array(a) => a,
        Value::Object(_) => {
            parsed = vec![edits.clone()];
            &parsed
        }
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
    for (i, e) in list.iter().enumerate() {
        let n = i + 1;
        let path = field(e, &["path", "file_path", "file", "filename"]).unwrap_or("").trim().to_string();
        if path.is_empty() {
            return Err(format!("edit {n} has no 'path'"));
        }
        let old = field(e, &["old_text", "old_string", "old_str", "search", "old"]).unwrap_or("").to_string();
        let new = field(e, &["new_text", "new_string", "new_str", "replace", "new", "content"]).map(str::to_string);
        let to = field(e, &["new_path", "to", "move_to", "target"]).map(str::to_string);
        let action = field(e, &["action", "type", "op"]).unwrap_or(if to.is_some() { "move" } else if old.is_empty() { "add" } else { "replace" }).to_ascii_lowercase();
        let action = match action.as_str() {
            "replace" | "update" | "edit" | "modify" => {
                if old.is_empty() {
                    return Err(format!("edit {n} ({path}): old_text is required for replace"));
                }
                Action::Replace { old, new: new.ok_or_else(|| format!("edit {n} ({path}): new_text is required for replace"))? }
            }
            "add" | "create" | "append" => Action::Add(new.ok_or_else(|| format!("edit {n} ({path}): new_text is required for add"))?),
            "delete" | "remove" => Action::Delete,
            "move" | "rename" => Action::Move(to.filter(|t| !t.trim().is_empty()).ok_or_else(|| format!("edit {n} ({path}): new_path is required for move"))?),
            other => return Err(format!("edit {n} ({path}): unknown action '{other}' (replace, add, delete or move)")),
        };
        out.push(Step { path, action });
    }
    Ok(out)
}

/// Hunk lines → the text before and after. A line without a prefix is taken
/// as context (models drop the space in front of empty lines).
fn hunk_texts(lines: &[&str]) -> (String, String) {
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for l in lines {
        match l.chars().next() {
            Some('+') => new.push(&l[1..]),
            Some('-') => old.push(&l[1..]),
            Some(' ') => {
                old.push(&l[1..]);
                new.push(&l[1..]);
            }
            _ => {
                old.push(l);
                new.push(l);
            }
        }
    }
    (old.join("\n"), new.join("\n"))
}

fn unquote(path: &str) -> String {
    let p = path.trim().trim_matches(['"', '\'']);
    p.split('\t').next().unwrap_or(p).trim().to_string()
}

/// Reads a `*** Begin Patch` envelope or a unified diff.
fn steps_from_text(text: &str) -> Result<Vec<Step>, String> {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let envelope = lines.iter().any(|l| l.starts_with("*** Update File:") || l.starts_with("*** Add File:") || l.starts_with("*** Delete File:"));
    if envelope {
        return envelope_steps(&lines);
    }
    let steps = diff_steps(&lines);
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
            let (old, new) = hunk_texts(cur);
            out.push(Hunk { spot: std::mem::take(spot), old, new });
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

fn envelope_steps(lines: &[&str]) -> Result<Vec<Step>, String> {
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
            out.push(Step { path: unquote(p), action: Action::Create(if text.is_empty() { String::new() } else { format!("{}\n", text.join("\n")) }) });
        } else if let Some(p) = l.strip_prefix("*** Delete File:") {
            out.push(Step { path: unquote(p), action: Action::Delete });
        } else if let Some(p) = l.strip_prefix("*** Update File:") {
            let path = unquote(p);
            let (to, body) = match body.first().and_then(|b| b.strip_prefix("*** Move to:")) {
                Some(t) => (Some(unquote(t)), &body[1..]),
                None => (None, body),
            };
            let h = hunks(body);
            if h.is_empty() && to.is_none() {
                return Err(format!("the section for {path} has no '-' or '+' lines"));
            }
            if !h.is_empty() {
                out.push(Step { path: path.clone(), action: Action::Hunks(h) });
            }
            if let Some(to) = to {
                out.push(Step { path, action: Action::Move(to) });
            }
        }
    }
    Ok(out)
}

fn diff_steps(lines: &[&str]) -> Vec<Step> {
    let side = |l: &str| -> Option<String> {
        let p = unquote(l);
        (p != "/dev/null").then(|| p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(&p).to_string())
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < lines.len() {
        let (Some(a), Some(b)) = (lines[i].strip_prefix("--- "), lines[i + 1].strip_prefix("+++ ")) else {
            i += 1;
            continue;
        };
        let (old, new) = (side(a), side(b));
        i += 2;
        let from = i;
        while i < lines.len() && !lines[i].starts_with("diff --git") && !(lines[i].starts_with("--- ") && lines.get(i + 1).is_some_and(|l| l.starts_with("+++ "))) {
            i += 1;
        }
        let body = &lines[from..i];
        match (old, new) {
            (Some(path), None) => out.push(Step { path, action: Action::Delete }),
            (None, Some(path)) => {
                let text: Vec<&str> = body.iter().filter_map(|l| l.strip_prefix('+')).collect();
                out.push(Step { path, action: Action::Create(format!("{}\n", text.join("\n"))) });
            }
            (Some(old), Some(new)) => {
                let h = hunks(body);
                if !h.is_empty() {
                    out.push(Step { path: old.clone(), action: Action::Hunks(h) });
                }
                if old != new {
                    out.push(Step { path: old, action: Action::Move(new) });
                }
            }
            (None, None) => {}
        }
    }
    out
}

fn steps(args: &Value) -> Result<Vec<Step>, String> {
    let mut steps = named_steps(args)?;
    // A patch that came through the shell is seen from the folder it ran in.
    if let Some(dir) = field(args, &["working_dir"]).map(str::trim).filter(|d| !d.is_empty()) {
        let inside = |p: &mut String| *p = Path::new(dir).join(&*p).to_string_lossy().into_owned();
        for s in &mut steps {
            inside(&mut s.path);
            if let Action::Move(to) = &mut s.action {
                inside(to);
            }
        }
    }
    Ok(steps)
}

fn named_steps(args: &Value) -> Result<Vec<Step>, String> {
    if let Some(text) = field(args, &["patch", "input", "diff", "patch_text"]).filter(|t| !t.trim().is_empty()) {
        return steps_from_text(text);
    }
    match args.get("edits").or_else(|| args.get("changes")) {
        Some(e) => steps_from_edits(e),
        // One edit given without the list around it.
        None if field(args, &["path", "file_path"]).is_some() => steps_from_edits(args),
        None => Err("missing 'edits' array".into()),
    }
}

/// What each step of a call replaces and what it puts there (empty for
/// what it only creates or appends), for the owner's forbidden phrases: a
/// phrase counts only where a call adds it. `None` when the call cannot be
/// read (it will be refused as it stands).
pub fn texts(args: &Value) -> Option<Vec<(String, String)>> {
    let steps = named_steps(args).ok()?;
    Some(
        steps
            .into_iter()
            .filter_map(|s| match s.action {
                Action::Replace { old, new } => Some((old, new)),
                Action::Add(t) | Action::Create(t) => Some((String::new(), t)),
                Action::Hunks(h) => Some((h.iter().map(|x| x.old.as_str()).collect::<Vec<_>>().join("\n"), h.iter().map(|x| x.new.as_str()).collect::<Vec<_>>().join("\n"))),
                Action::Delete | Action::Move(_) => None,
            })
            .collect(),
    )
}

/// The files a call would change, for checkpoints.
pub fn touched(args: &Value, scope: &WorkspaceScope) -> Vec<PathBuf> {
    let names: Vec<String> = match steps(args) {
        Ok(list) => list
            .into_iter()
            .flat_map(|s| match s.action {
                Action::Move(to) => vec![s.path, to],
                _ => vec![s.path],
            })
            .collect(),
        // It will be refused as it stands; what it names is still what it is about.
        Err(_) => args.get("edits").and_then(Value::as_array).into_iter().flatten().filter_map(|e| e.get("path").and_then(Value::as_str).map(str::to_string)).collect(),
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for n in names {
        if let Ok(p) = resolve_scoped_path(&n, scope) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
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
    let mut to = command.find("*** End Patch").map(|e| e + "*** End Patch".len()).unwrap_or(command.len());
    // The heredoc's own words: `<<'EOF'` in front, `EOF` behind; `@'` and `'@` in PowerShell.
    let mut front = command.get(found.get(0)?.end()..from)?.trim().to_string();
    let mut back = command[to..].trim();
    if let Some(at) = front.find("<<") {
        let mark: String = front[at + 2..].trim_start_matches(['-', ' ']).chars().take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|')).collect();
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
    /// `None`: the file will be deleted.
    text: Option<String>,
    /// Not text: can only be moved or deleted.
    raw: bool,
    moved_from: Option<PathBuf>,
    notes: Vec<String>,
}

struct Stage<'a> {
    cx: &'a FileCtx<'a>,
    files: Vec<Staged>,
}

impl Stage<'_> {
    fn open(&mut self, name: &str) -> Result<usize, String> {
        let path = resolve_scoped_path(name, self.cx.scope).map_err(|(_, m)| format!("{name}: {m}"))?;
        if let Some(i) = self.files.iter().position(|f| f.path == path) {
            return Ok(i);
        }
        if path.is_dir() {
            return Err(format!("{name} is a folder"));
        }
        let before = if path.exists() { Some(text_file::read(&path).map_err(|e| format!("{name}: {}", text_file::explain(&e)))?) } else { None };
        let (mut text, mut encoding, mut raw) = (None, Encoding::Utf8, false);
        if let Some(b) = &before {
            match text_file::decode(b) {
                Ok((t, e)) => (text, encoding) = (Some(t), e),
                Err(_) => raw = true,
            }
        }
        self.files.push(Staged { path, before, old_text: text.clone().unwrap_or_default(), encoding, text, raw, moved_from: None, notes: Vec::new() });
        Ok(self.files.len() - 1)
    }

    fn step(&mut self, s: &Step) -> Result<(), String> {
        let name = s.path.as_str();
        let i = self.open(name)?;
        let gone = self.files[i].text.is_none() && !self.files[i].raw;
        if self.files[i].raw && !matches!(s.action, Action::Delete | Action::Move(_)) {
            return Err(format!("{name} is a binary file"));
        }
        if gone && !matches!(s.action, Action::Add(_) | Action::Create(_)) {
            return Err(super::files::not_found(name, &self.files[i].path, self.cx.scope));
        }
        match &s.action {
            Action::Replace { old, new } => {
                self.change(i, name, old, new, &Pick::default(), true)?;
            }
            Action::Hunks(list) => {
                let count = |f: &Staged| f.text.as_deref().unwrap_or("").matches('\n').count() as i64;
                let before = count(&self.files[i]);
                let mut after = 0;
                for (n, h) in list.iter().enumerate() {
                    let grown = count(&self.files[i]) - before;
                    // The same @@ lines once more: the next change in that function.
                    let again = n > 0 && list[n - 1].spot.anchors == h.spot.anchors;
                    after = self.hunk(i, name, h, after, grown, again)?;
                }
            }
            Action::Add(new) | Action::Create(new) => {
                if let Some(line) = edit_match::omission(new, "", &self.files[i].old_text) {
                    return Err(omission_error(name, &line));
                }
                let appends = matches!(s.action, Action::Add(_));
                let f = &mut self.files[i];
                match &mut f.text {
                    Some(t) if !t.trim().is_empty() => {
                        if !appends {
                            return Err(format!("{name} exists already; use '*** Update File' to change it"));
                        }
                        let eol = edit_match::line_break(t);
                        if !t.ends_with('\n') && !new.starts_with('\n') {
                            t.push_str(eol);
                        }
                        t.push_str(&edit_match::with_line_breaks(new, eol));
                    }
                    _ => {
                        let text = text_file::breaks_for_new(&f.path, new);
                        if f.before.is_none() {
                            f.encoding = text_file::encoding_for_new(&f.path, &text);
                        }
                        f.text = Some(text);
                    }
                }
            }
            Action::Delete => {
                self.files[i].text = None;
                self.files[i].raw = false;
            }
            Action::Move(to) => {
                let j = self.open(to)?;
                if j == i {
                    return Err(format!("{name} is moved onto itself"));
                }
                if self.files[j].text.is_some() || self.files[j].raw {
                    return Err(format!("cannot move {name}: {to} exists already"));
                }
                let f = &mut self.files[i];
                let (text, raw, encoding, old_text, from) = (f.text.take(), std::mem::take(&mut f.raw), f.encoding, f.old_text.clone(), f.path.clone());
                let notes = std::mem::take(&mut f.notes);
                let t = &mut self.files[j];
                (t.text, t.raw, t.encoding, t.old_text, t.moved_from, t.notes) = (text, raw, encoding, old_text, Some(from), notes);
            }
        }
        Ok(())
    }

    /// Replaces text in a staged file; returns the line the change ended at.
    /// Unless the place is `sure`, others that fit as well are told.
    fn change(&mut self, i: usize, name: &str, old: &str, new: &str, pick: &Pick, sure: bool) -> Result<usize, String> {
        let hay = self.files[i].text.clone().unwrap_or_default();
        if old == new {
            return Err(format!("old_text and new_text are the same for {name}"));
        }
        if let Some(line) = edit_match::omission(new, old, &hay) {
            return Err(omission_error(name, &line));
        }
        let e = edit_text(&hay, old, new, name, pick)?;
        let f = &mut self.files[i];
        if let Some(note) = e.how.note() {
            f.notes.push(format!("line {}: {note}", e.first_line));
        }
        if !sure && !e.others.is_empty() && pick.near != Some(e.first_line) {
            let others: Vec<String> = e.others.iter().take(6).map(usize::to_string).collect();
            f.notes.push(format!("line {}: the same text is also at line {}; if another place was meant, name it with an @@ line (its class or function)", e.first_line, others.join(", ")));
        }
        let grown = e.text.matches('\n').count() as i64 - hay.matches('\n').count() as i64;
        f.text = Some(e.text);
        Ok((e.last_line as i64 + grown).max(0) as usize)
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
        if h.old.is_empty() {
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
            let eol = edit_match::line_break(&hay);
            let lines: Vec<&str> = hay.split_inclusive('\n').collect();
            let at = at.min(lines.len());
            let mut text: String = lines[..at].concat();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push_str(eol);
            }
            text.push_str(&edit_match::with_line_breaks(&h.new, eol));
            text.push_str(eol);
            text.push_str(&lines[at..].concat());
            self.files[i].text = Some(text);
            return Ok(at + h.new.lines().count());
        }
        // In order first (the anchor line itself may be part of the hunk); a
        // hunk out of order is still found when it is unique.
        let mut pick = Pick { after: Some(after), near: line.map(|l| l.0), last: *at_end, ..Default::default() };
        let mut sure = *at_end;
        match &anchor {
            // Without that line the text alone has to say where it belongs.
            Err(a) => {
                let note = no_anchor(&all, a, name);
                let end = self.change(i, name, &h.old, &h.new, &Pick::default(), true).map_err(|e| format!("{note} {e}"))?;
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
        self.change(i, name, &h.old, &h.new, &pick, sure)
    }
}

pub fn omission_error(name: &str, line: &str) -> String {
    format!("the new text for {name} contains the placeholder line `{line}`, which would be written into the file as it is. Write the full text, or use smaller replacements that leave the unchanged parts out of both old_text and new_text.")
}

fn rel(scope: &WorkspaceScope, path: &Path) -> String {
    let full = clean_win_path(path);
    let root = clean_win_path(&std::fs::canonicalize(&scope.project_path).unwrap_or_else(|_| PathBuf::from(&scope.project_path)));
    Path::new(&full).strip_prefix(&root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or(full)
}

pub fn apply_patch(cx: &FileCtx, args: &Value) -> ToolExecutionResult {
    let steps = match steps(args) {
        Ok(s) if s.is_empty() => return err("the patch has no edits"),
        Ok(s) => s,
        Err(e) => return err(&e),
    };
    let mut stage = Stage { cx, files: Vec::new() };
    let mut failures: Vec<String> = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        if let Err(e) = stage.step(s) {
            failures.push(if steps.len() > 1 { format!("edit {} of {}: {e}", i + 1, steps.len()) } else { e });
        }
    }
    if !failures.is_empty() {
        let shown = failures.len().min(4);
        let mut msg = failures[..shown].join("\n\n");
        if failures.len() > shown {
            msg.push_str(&format!("\n\n… and {} more edit(s) that do not fit.", failures.len() - shown));
        }
        if steps.len() > 1 {
            msg.push_str(&format!("\n\nNothing was written. Fix {} and send the whole patch again.", if failures.len() == 1 { "this edit" } else { "these edits" }));
        }
        return err(&msg);
    }
    // Encode everything before the first write.
    let mut plan: Vec<(usize, Option<Vec<u8>>)> = Vec::new();
    for (i, f) in stage.files.iter().enumerate() {
        let after = match (&f.text, f.raw) {
            (Some(t), _) => match text_file::encode(t, f.encoding) {
                Ok(b) => Some(b),
                Err(e) => return err(&format!("{}: {e}", rel(cx.scope, &f.path))),
            },
            // A binary file, moved here or untouched.
            (None, true) => match &f.moved_from {
                Some(m) => stage.files.iter().find(|x| x.path == *m).and_then(|x| x.before.clone()),
                None => f.before.clone(),
            },
            (None, false) => None,
        };
        if after != f.before {
            plan.push((i, after));
        }
    }
    let dry = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    if !dry {
        let mut done: Vec<usize> = Vec::new();
        for (i, after) in &plan {
            let f = &stage.files[*i];
            let res = match after {
                Some(b) => text_file::write(&f.path, b),
                None => std::fs::remove_file(&f.path),
            };
            if let Err(e) = res {
                for j in done.iter().rev() {
                    let d = &stage.files[*j];
                    let _ = match &d.before {
                        Some(b) => text_file::write(&d.path, b),
                        None => std::fs::remove_file(&d.path),
                    };
                }
                return err(&format!("could not write {}: {}. Nothing was changed.", rel(cx.scope, &f.path), text_file::explain(&e)));
            }
            done.push(*i);
        }
    }
    let mut rows = Vec::new();
    let mut events: Vec<Value> = Vec::new();
    for (i, after) in &plan {
        let f = &stage.files[*i];
        let name = rel(cx.scope, &f.path);
        let new_text = f.text.clone().unwrap_or_default();
        let mut ev = file_edit(cx.call_id, "apply_patch", &f.path, &f.old_text, &new_text, f.before.is_none() && f.moved_from.is_none());
        let stats = format!("+{}/-{}", ev["added"], ev["deleted"]);
        match (after, &f.moved_from) {
            (None, _) if stage.files.iter().any(|x| x.moved_from.as_ref() == Some(&f.path)) => continue,
            (None, _) => {
                ev["action"] = json!("delete");
                rows.push(format!("- deleted {name}"));
            }
            (Some(_), Some(from)) => {
                ev["action"] = json!("move");
                let changed = if f.old_text == new_text { String::new() } else { format!(" ({stats})") };
                rows.push(format!("- moved {} to {name}{changed}", rel(cx.scope, from)));
            }
            (Some(_), None) => rows.push(format!("- {} {name} ({stats})", if f.before.is_none() { "created" } else { "updated" })),
        }
        events.push(ev);
        rows.extend(f.notes.iter().map(|n| format!("  ({n})")));
        if let (Some(b), false) = (after, dry) {
            file_state::was_written(cx.reader, &f.path, file_state::hash(b));
        }
    }
    if rows.is_empty() {
        return ok("The files already have this content; nothing changed.".into());
    }
    let head = if dry { "Dry run: every edit fits. Nothing was written." } else { "Patch applied:" };
    let mut r = ok(format!("{head}\n{}", rows.join("\n")));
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
    fn edits_crlf_files_and_reports_every_file() {
        let ws = Ws::new();
        ws.put("a.rs", "one\r\ntwo\r\nthree\r\n");
        ws.put("b.txt", "x\n");
        let r = ws.run(json!({ "edits": [
            { "path": "a.rs", "action": "replace", "old_text": "one\ntwo", "new_text": "one\n2" },
            { "path": "a.rs", "action": "replace", "old_text": "three", "new_text": "3\n4" },
            { "path": "b.txt", "action": "add", "new_text": "y" },
            { "path": "sub/new.md", "action": "add", "new_text": "# Hi\n" },
        ] }));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(ws.read("a.rs"), "one\r\n2\r\n3\r\n4\r\n");
        assert_eq!(ws.read("b.txt"), "x\ny");
        assert_eq!(ws.read("sub/new.md"), "# Hi\n");
        assert_eq!(r.file_edits.len(), 3);
        assert!(r.file_edits[0]["diff"].as_str().unwrap().contains("+2"));
        assert!(r.output.contains("- updated a.rs (+3/-2)") && r.output.contains("- created sub/new.md"), "{}", r.output);
    }

    #[test]
    fn nothing_is_written_when_one_edit_does_not_fit() {
        let ws = Ws::new();
        ws.put("a.txt", "alpha\nbeta\ngamma\n");
        ws.put("b.txt", "1\n");
        let r = ws.run(json!({ "edits": [
            { "path": "b.txt", "action": "replace", "old_text": "1", "new_text": "2" },
            { "path": "a.txt", "action": "replace", "old_text": "alpha\nbeto\ngamma", "new_text": "x" },
            { "path": "missing.txt", "action": "replace", "old_text": "q", "new_text": "w" },
        ] }));
        assert!(r.is_error);
        assert_eq!(ws.read("b.txt"), "1\n");
        assert!(r.output.contains("edit 2 of 3") && r.output.contains("! 2| beta") && r.output.contains("edit 3 of 3") && r.output.contains("Nothing was written"), "{}", r.output);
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
        assert!(in_command("echo '*** Begin Patch'").is_none() && in_command(&format!("apply_patches <<'EOF'\n{patch}\nEOF")).is_none());
        // Seen from another folder.
        fs::create_dir_all(ws.dir.join("sub")).unwrap();
        let r = ws.run(json!({ "patch": "*** Begin Patch\n*** Add File: deep/a.txt\n+x\n*** End Patch", "working_dir": "sub" }));
        assert!(!r.is_error && ws.read("sub/deep/a.txt") == "x\n", "{}", r.output);
        let moved = touched(&json!({ "patch": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** End Patch", "working_dir": "sub" }), &ws.scope);
        assert!(moved.len() == 2 && moved.iter().all(|p| p.parent().unwrap().ends_with("sub")), "checkpoints see the same files: {moved:?}");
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
