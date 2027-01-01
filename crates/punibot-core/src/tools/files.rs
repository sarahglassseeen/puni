//! File tools: read_file (text, images, PDF, Office), write_file, edit_file,
//! list_dir, find_files and grep. Every path goes through
//! `workspaces::resolve_file`, so the workspace boundary holds.

use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::docs;
use super::edit_match::{self, Pick};
use super::file_state::{self, Known};
use super::ignore::Ignore;
use super::text_file;
use super::{err, ok, ToolExecutionResult};
use crate::rules::closed::Closed;
use crate::state::WorkspaceScope;
use crate::workspaces::{clean_win_path, composed, resolve_file};

const MAX_CHARS: usize = 128_000;
const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 2000;
const MAX_PDF_PAGES: usize = 20;
const MAX_GREP_PDF_PAGES: usize = 100;
/// So long a search goes on to another file, or page of a PDF.
const SEARCH_TIME: Duration = Duration::from_secs(30);
/// Characters of a page of search results.
const MAX_RESULT_CHARS: usize = 20_000;
/// Characters of one line `read_file` shows, and `grep`.
const MAX_LINE_CHARS: usize = 2_000;
const GREP_LINE_CHARS: usize = 400;

/// Folders of tools: nothing in them was written for the project.
const TOOL_DIRS: &[&str] = &[
    ".git", "node_modules", "__pycache__", ".venv", ".tox", ".mypy_cache", ".pytest_cache", ".ruff_cache", ".coverage", ".worktrees", ".worktree", ".nanobot", ".next", ".nuxt", ".svelte-kit",
    ".turbo", ".parcel-cache", ".gradle", ".vs", ".terraform",
];
/// Folders that usually hold what a build made, but may be the project's own:
/// in a repository its `.gitignore` says which.
const OUTPUT_DIRS: &[&str] = &["build", "dist", "target", "venv", "htmlcov"];

fn tool_dir(name: &str) -> bool {
    TOOL_DIRS.contains(&name) || name.starts_with(".verify-")
}

/// A folder tools or builds fill: nothing in it is the owner's work.
pub(crate) fn made_by_tools(name: &str) -> bool {
    tool_dir(name) || OUTPUT_DIRS.contains(&name)
}

/// The files below a folder, those aside that the project's `.gitignore` names.
pub(crate) fn files_below(dir: &Path) -> impl Iterator<Item = PathBuf> {
    walk(dir, Leave::Ignored, &[]).filter(|e| !e.is_dir).map(|e| e.path)
}

/// A tool made this folder and says so: Python its environments, Cargo its `target`.
fn marked_as_output(dir: &Path) -> bool {
    dir.join("pyvenv.cfg").exists() || dir.join("CACHEDIR.TAG").exists()
}

/// Characters of a page `read_file` may return, for the configured size of a
/// tool result. A file is read to be worked on: with the default size one of
/// 700 to 1,500 lines comes in one piece. A size the user set counts as it is.
pub fn page_chars(configured: usize) -> usize {
    if configured == 32_000 { 50_000 } else { configured }
}

fn s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

// (Arguments the schema does not list any more arrive as they were written: "2", "true".)
fn u(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)).or_else(|| v.as_str()?.trim().parse().ok()))
}

fn b(args: &Value, key: &str) -> bool {
    args.get(key).is_some_and(|v| v.as_bool() == Some(true) || v.as_str().is_some_and(|t| t.eq_ignore_ascii_case("true")))
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// A file as answers name it: seen from the working folder where it lies in
/// there. The model writes paths the way it reads them.
pub fn shown(scope: &WorkspaceScope, path: &Path) -> String {
    let full = clean_win_path(path);
    let root = clean_win_path(&fs::canonicalize(&scope.project_path).unwrap_or_else(|_| PathBuf::from(&scope.project_path)));
    Path::new(&full).strip_prefix(&root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or(full)
}

// ------------------------------------------------------------------ read_file

/// Who reads or writes, and how much may come back.
pub struct FileCtx<'a> {
    pub scope: &'a WorkspaceScope,
    /// Whose context the text goes into (`file_state`).
    pub reader: &'a str,
    pub call_id: &'a str,
    /// Characters a result may have.
    pub max_chars: usize,
}

pub fn detect_image_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else if is_bmp(head) {
        Some("image/bmp")
    } else {
        None
    }
}

/// The two letters alone begin many a text (`BM01/QT-05: Phiếu đề nghị`): the
/// zeros behind the size and the length of the header tell the picture.
fn is_bmp(head: &[u8]) -> bool {
    head.starts_with(b"BM") && head.get(6..10).is_some_and(|z| z == [0u8; 4]) && head.get(14..18).is_some_and(|h| matches!(h, [12 | 16 | 40 | 52 | 56 | 64 | 108 | 124, 0, 0, 0]))
}

/// By its first bytes a picture of a format models do not take: providers refuse
/// the whole request for one.
pub fn other_picture(head: &[u8]) -> Option<&'static str> {
    // `ftyp` and the name of the format, behind a length.
    match head.get(8..12).filter(|_| head.get(4..8) == Some(b"ftyp".as_slice())) {
        Some(b"avif" | b"avis") => Some("an AVIF picture"),
        Some(b"heic" | b"heix" | b"hevc" | b"heim" | b"heis" | b"mif1" | b"msf1") => Some("a HEIC picture"),
        _ if is_bmp(head) => Some("a BMP picture"),
        _ if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") => Some("a TIFF picture"),
        // (Behind the number of pictures comes the first one's size, colours and a zero.)
        _ if head.starts_with(&[0, 0, 1, 0]) && head.get(4..6).is_some_and(|n| n != [0u8, 0]) && head.get(9) == Some(&0) => Some("an ICO picture"),
        _ => None,
    }
}

/// Decode file bytes to text: honours UTF-8/UTF-16 BOMs, falls back to
/// Windows-1252-ish Latin-1 for non-UTF-8 text, and refuses binary data.
pub fn decode_text(bytes: &[u8]) -> Result<String, &'static str> {
    text_file::decode(bytes).map(|(t, _)| t)
}

fn clip_line(line: &str, max: usize) -> String {
    let n = line.chars().count();
    if n <= max {
        line.to_string()
    } else {
        let cut: String = line.chars().take(max).collect();
        format!("{cut}… [{} more characters in this line]", n - max)
    }
}

/// Share of neighbouring letter pairs two names have in common.
fn alike(a: &str, b: &str) -> f32 {
    let grams = |s: &str| s.chars().collect::<Vec<_>>().windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>();
    let (ga, mut gb) = (grams(a), grams(b));
    let total = ga.len() + gb.len();
    if total == 0 {
        return 0.0;
    }
    let hits = ga.iter().filter(|g| gb.iter().position(|x| x == *g).map(|i| gb.swap_remove(i)).is_some()).count();
    2.0 * hits as f32 / total as f32
}

/// "File not found", with files the model probably meant: the same name
/// elsewhere in the project, or a similar one in the same folder.
pub fn not_found(raw: &str, path: &Path, scope: &WorkspaceScope) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let root = fs::canonicalize(&scope.project_path).unwrap_or_else(|_| PathBuf::from(&scope.project_path));
    let show = |p: &Path| {
        let clean = PathBuf::from(clean_win_path(p));
        clean.strip_prefix(clean_win_path(&root)).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| clean.to_string_lossy().to_string())
    };
    let mut hints: Vec<String> = Vec::new();
    if !name.is_empty() {
        let started = std::time::Instant::now();
        if let Some(rd) = path.parent().and_then(|d| fs::read_dir(d).ok()) {
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name).to_string();
            let mut near: Vec<(f32, String)> = rd
                .flatten()
                .take(3_000)
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_lowercase();
                    let s = if n.rsplit_once('.').map(|(s, _)| s).unwrap_or(&n) == stem { 1.0 } else { alike(&n, &name) };
                    (s >= 0.55).then(|| (s, show(&e.path())))
                })
                .collect();
            near.sort_by(|a, b| b.0.total_cmp(&a.0));
            hints.extend(near.into_iter().take(3).map(|(_, p)| p));
        }
        if hints.is_empty() && root.parent().is_some() {
            for e in walk(&root, Leave::Ignored, &[]) {
                if !e.is_dir && e.path.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase() == name) {
                    hints.push(show(&e.path));
                }
                if hints.len() >= 4 || started.elapsed().as_millis() > 900 {
                    break;
                }
            }
        }
    }
    if hints.is_empty() {
        format!("File not found: {raw}. Look for it with find_files (relative paths start at {}).", clean_win_path(&root))
    } else {
        format!("File not found: {raw}. Did you mean {}?", hints.join(" or "))
    }
}

pub fn read_file(cx: &FileCtx, args: &Value) -> ToolExecutionResult {
    let Some(raw) = s(args, "path").filter(|p| !p.trim().is_empty()) else {
        return err("missing 'path'");
    };
    let path = match crate::workspaces::resolve_read_path(raw, cx.scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return err(&not_found(raw, &path, cx.scope)),
    };
    if meta.is_dir() {
        let mut r = list_dir(cx.scope, &json!({ "path": raw }));
        if !r.is_error {
            r.output = format!("({raw} is a folder. Its entries:)\n{}", r.output);
        }
        return r;
    }
    if meta.len() > MAX_FILE_BYTES {
        return err(&format!("File too large to read ({:.1} MiB). Maximum is 100 MiB.", meta.len() as f64 / 1048576.0));
    }
    let room = cx.max_chars.clamp(2_000, MAX_CHARS);
    let ext = docs::ext_of(&path);
    let offset = u(args, "offset").unwrap_or(1).max(1) as usize;
    let limit = u(args, "limit").filter(|&l| l > 0).map(|l| l as usize).unwrap_or(DEFAULT_LIMIT);
    if ext == "pdf" {
        return read_pdf(&path, s(args, "pages"), room);
    }
    if docs::is_office(&ext) {
        return read_office(&path, offset, limit, room);
    }
    let bytes = match text_file::read(&path) {
        Ok(b) => b,
        Err(e) => return err(&format!("Error reading {raw}: {}", text_file::explain(&e))),
    };
    let hash = file_state::hash(&bytes);
    if bytes.is_empty() {
        file_state::was_read(cx.reader, &path, "", hash);
        return ok(format!("(Empty file: {raw})"));
    }
    if let Some(what) = other_picture(&bytes) {
        // (Windows opens the others without a program of its own.)
        if matches!(what, "an AVIF picture" | "a HEIC picture") {
            return err(&format!("{raw} is {what}, a format models cannot look at. Turn it into a PNG with a program (ffmpeg, ImageMagick, python with Pillow) and read that."));
        }
        // (Into the folder for temporary files: a restricted chat may not write beside a picture from elsewhere.)
        let (full, stem) = (clean_win_path(&path).replace('\'', "''"), path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
        return err(&format!("{raw} is {what}, a format models cannot look at. Turn it into a PNG in PowerShell and read /tmp/{stem}.png: Add-Type -AssemblyName System.Drawing; $p = [Drawing.Image]::FromFile('{full}'); $p.Save((Join-Path $env:TEMP '{}.png'), [Drawing.Imaging.ImageFormat]::Png); $p.Dispose()", stem.replace('\'', "''")));
    }
    if let Some(mime) = detect_image_mime(&bytes[..bytes.len().min(64)]) {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut r = ok(format!("(Image file: {raw})"));
        r.images.push(format!("data:{mime};base64,{b64}"));
        return r;
    }
    let range = format!("{offset}|{limit}");
    if !b(args, "force") && file_state::already_shown(cx.reader, &path, &range, hash) {
        return ok(format!("[File unchanged since you read these lines a few steps ago: {raw}. Use that text. If it is gone, the same call returns it again.]"));
    }
    let (text, encoding) = match text_file::decode(&bytes) {
        Ok(t) => t,
        Err("binary") => return err(&format!("Cannot read binary file {raw} ({} bytes). Only text, images, PDF and Office files can be read.", meta.len())),
        Err(e) => return err(&format!("Error reading {raw}: {e}")),
    };
    let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let total = if text.ends_with('\n') { lines.len() - 1 } else { lines.len() };
    if total == 0 {
        return ok(format!("(Empty file: {raw})"));
    }
    if offset > total {
        return err(&format!("offset {offset} is beyond end of file ({total} lines)"));
    }
    let mut out = String::new();
    // The notes at the end need some of the room.
    let mut left = room - 400;
    let mut end = offset - 1;
    // The lines shown in full: of one that was cut nobody knows the rest.
    let mut seen: Vec<(usize, usize)> = Vec::new();
    for (i, line) in lines.iter().enumerate().take(total).skip(offset - 1).take(limit) {
        let rendered = format!("{}| {}\n", i + 1, clip_line(line, MAX_LINE_CHARS));
        let size = rendered.chars().count();
        if size > left && end >= offset {
            break;
        }
        left = left.saturating_sub(size);
        out.push_str(&rendered);
        end = i + 1;
        if line.chars().count() <= MAX_LINE_CHARS {
            match seen.last_mut() {
                Some(l) if l.1 == i => l.1 = end,
                _ => seen.push((end, end)),
            }
        }
    }
    if end < total {
        out.push_str(&format!("\n(Showing lines {offset}-{end} of {total}. Use offset={} to continue.)", end + 1));
    } else {
        out.push_str(&format!("\n(End of file — {total} lines total)"));
    }
    if encoding == text_file::Encoding::Bytes {
        out.push_str("\n(Not UTF-8: accented characters may look wrong here; they stay as they are when you edit other text.)");
    }
    if encoding == text_file::Encoding::Broken {
        out.push_str("\n(Some bytes of this file are no text; each is shown as \u{fffd} and stays as it is when you edit.)");
    }
    if seen == [(1, total)] {
        seen = vec![(1, usize::MAX)];
    }
    file_state::lines_read(cx.reader, &path, &range, hash, seen);
    ok(out)
}

fn read_pdf(path: &Path, pages: Option<&str>, room: usize) -> ToolExecutionResult {
    let ex = match docs::pdf_pages(path, pages, MAX_PDF_PAGES, room - 400) {
        Ok(e) => e,
        Err(e) if e.starts_with("failed") || e.starts_with("it is locked") => return err(&format!("Error reading PDF: {e}")),
        Err(e) => return err(&format!("Invalid page range '{}': {e}.", pages.unwrap_or(""))),
    };
    if ex.text.is_empty() {
        return ok(format!("(PDF has no extractable text: {})", clean_win_path(path)));
    }
    let mut out = ex.text;
    if ex.truncated {
        out.push_str(&format!("\n\n(Page {} was truncated; the remaining text on this page is not shown.)", ex.end_page + 1));
    }
    if ex.end_page + 1 < ex.total_pages {
        let next_start = ex.end_page + 2;
        let next_end = (ex.end_page + 1 + MAX_PDF_PAGES).min(ex.total_pages);
        out.push_str(&format!(
            "\n\n(Showing pages {}-{} of {}. Use pages='{next_start}-{next_end}' to continue.)",
            ex.start_page + 1,
            ex.end_page + 1,
            ex.total_pages
        ));
    }
    ok(out)
}

fn read_office(path: &Path, offset: usize, limit: usize, room: usize) -> ToolExecutionResult {
    let ext = docs::ext_of(path).to_uppercase();
    let lines = match docs::office_lines(path) {
        Ok(l) => l,
        Err(e) => return err(&format!("Error reading {ext} file: {e}")),
    };
    if lines.is_empty() {
        return ok(format!("({ext} has no extractable text: {})", clean_win_path(path)));
    }
    let total = lines.len();
    if offset > total {
        return err(&format!("offset {offset} is beyond end of extracted document ({total} lines)"));
    }
    let mut out = String::new();
    let mut left = room - 400;
    let mut end = offset - 1;
    for (i, l) in lines.iter().enumerate().skip(offset - 1).take(limit) {
        let rendered = format!("{}| {}\n", i + 1, clip_line(&l.shown(), room / 2));
        let size = rendered.chars().count();
        if size > left && end >= offset {
            break;
        }
        left = left.saturating_sub(size);
        out.push_str(&rendered);
        end = i + 1;
    }
    if end < total {
        out.push_str(&format!("\n(Showing extracted lines {offset}-{end} of {total}. Use offset={} to continue.)", end + 1));
    } else {
        out.push_str(&format!("\n(End of document — {total} extracted lines total)"));
    }
    ok(out)
}

// ----------------------------------------------------------------- write/edit

pub fn count_line_diff(old: &str, new: &str) -> (usize, usize) {
    // Multiset line diff: good enough for +N/-M badges.
    let mut counts: HashMap<&str, i64> = HashMap::new();
    for l in old.lines() {
        *counts.entry(l).or_default() += 1;
    }
    let mut added = 0usize;
    for l in new.lines() {
        let c = counts.entry(l).or_default();
        if *c > 0 {
            *c -= 1;
        } else {
            added += 1;
        }
    }
    let deleted = counts.values().filter(|&&c| c > 0).map(|&c| c as usize).sum();
    (added, deleted)
}

/// A unified diff (`@@` hunks, `+`/`-`/` ` lines, `context` lines around
/// each change), at most `max_lines` lines. Common prefix and suffix are
/// skipped first; the middle is diffed by LCS when small enough, else shown
/// as one removed block and one added block.
pub fn unified_diff(old: &str, new: &str, context: usize, max_lines: usize) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    // (op, line): ' ' keep, '-' removed, '+' added, over the whole files.
    let ops = edit_match::line_ops(&a, &b);

    // Group changes into hunks with context.
    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| o.0 != ' ').map(|(i, _)| i).collect();
    let mut out = Vec::new();
    let mut k = 0;
    while k < changed.len() {
        let start = changed[k].saturating_sub(context);
        let mut end = changed[k];
        while k + 1 < changed.len() && changed[k + 1] <= end + 2 * context + 1 {
            k += 1;
            end = changed[k];
        }
        let end = (end + context + 1).min(ops.len());
        // Line numbers of the hunk start in old and new.
        let old_start = ops[..start].iter().filter(|o| o.0 != '+').count() + 1;
        let new_start = ops[..start].iter().filter(|o| o.0 != '-').count() + 1;
        let old_len = ops[start..end].iter().filter(|o| o.0 != '+').count();
        let new_len = ops[start..end].iter().filter(|o| o.0 != '-').count();
        out.push(format!("@@ -{old_start},{old_len} +{new_start},{new_len} @@"));
        for (op, line) in &ops[start..end] {
            out.push(format!("{op}{line}"));
        }
        k += 1;
        if out.len() >= max_lines {
            out.truncate(max_lines);
            out.push("… (diff truncated)".into());
            break;
        }
    }
    out.join("\n")
}

pub fn file_edit(call_id: &str, tool: &str, path: &Path, old: &str, new: &str, created: bool) -> Value {
    let (added, deleted) = count_line_diff(old, new);
    let diff = text_file::readable(unified_diff(old, new, 3, 400));
    json!({
        "diff": diff,
        "call_id": call_id,
        "tool": tool,
        "path": clean_win_path(path),
        "action": if created { "create" } else { "edit" },
        "added": added,
        "deleted": deleted,
        "status": "done",
    })
}

/// Lines a whole new text may drop without a question although the
/// conversation never saw them: the template of a generator, a short note.
const UNSEEN_LINES: usize = 30;
/// The same in characters, for files with few but very long lines.
const UNSEEN_CHARS: usize = 12_000;

/// Lines of `old` that are gone in `new` and not among the `seen` ones, with
/// their numbers. A line that only stands elsewhere now is not gone.
fn lost_unseen<'a>(old: &'a str, new: &str, seen: &[(usize, usize)]) -> Vec<(usize, &'a str)> {
    let mut kept: HashMap<&str, usize> = HashMap::new();
    for l in new.lines() {
        *kept.entry(l.trim_end()).or_default() += 1;
    }
    let mut lost = Vec::new();
    for (i, l) in old.lines().map(str::trim_end).enumerate() {
        match kept.get_mut(l).filter(|n| **n > 0) {
            Some(n) => *n -= 1,
            None if l.is_empty() || file_state::covers(seen, i + 1) => {}
            None => lost.push((i + 1, l)),
        }
    }
    lost
}

fn lost_rows(lost: &[(usize, &str)]) -> String {
    let mut rows: Vec<String> = lost.iter().take(UNSEEN_LINES).map(|(n, l)| format!("{n}| {}", clip_line(l, 160))).collect();
    if lost.len() > rows.len() {
        rows.push(format!("… and {} more", lost.len() - rows.len()));
    }
    rows.join("\n")
}

pub fn write_file(cx: &FileCtx, args: &Value) -> ToolExecutionResult {
    let Some(raw) = s(args, "path").filter(|p| !p.trim().is_empty()) else {
        return err("missing 'path'");
    };
    let path = match resolve_file(raw, cx.scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    if let Some(why) = no_text_format(raw, &path) {
        return err(&why);
    }
    let confirmed = b(args, "confirm");
    let refused = file_state::take_refused(cx.reader, &path);
    // A JSON file is sometimes sent as an object instead of its text.
    let content = match args.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(v @ (Value::Object(_) | Value::Array(_))) => format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default()),
        _ => match &refused {
            Some((text, _)) if confirmed => text.clone(),
            _ if confirmed => return err(&format!("no text is kept for {raw}: send write_file with path and content")),
            _ => return err("missing 'content'"),
        },
    };
    if path.is_dir() {
        return err(&format!("{raw} is a folder, not a file"));
    }
    // What cannot be written now need not be sent again. (`asked`: the hash of
    // the text it may replace without a question, see `settled`.)
    let later = |why: &str, text: String, asked: u64| {
        file_state::keep_refused(cx.reader, &path, text, asked);
        let call = json!({ "path": raw, "confirm": true });
        err(&format!("failed to write {raw}: {why}. Nothing was written, your text is kept: to try again, call write_file with {call} and no content."))
    };
    let before = match text_file::read_if_there(&path) {
        Ok(b) => b,
        // It is there: taken for a new file, it would be written over unseen.
        Err(e) => return later(&format!("what it holds now cannot be read: {}", text_file::explain(&e)), content, refused.map_or(0, |(_, asked)| asked)),
    };
    // A line that looks as if it stood for text left out: asked about once.
    let meant = confirmed && refused.as_ref().is_some_and(|(text, _)| *text == content);
    let stands_for = |line: &str, text: String| {
        file_state::keep_refused(cx.reader, &path, text, 0);
        let call = json!({ "path": raw, "confirm": true });
        err(&format!("{} Your text is kept: if the line is meant just as it stands, call write_file with {call} and no content.", super::patch::omission_error(raw, line)))
    };
    let existed = before.is_some();
    let mut old_text = String::new();
    let mut unseen = None;
    let (text, encoding) = match &before {
        Some(b) if !b.iter().all(u8::is_ascii_whitespace) => {
            let disk = file_state::hash(b);
            let state = file_state::known(cx.reader, &path, disk);
            let seen = file_state::seen_lines(cx.reader, &path, disk).unwrap_or_default();
            // Asked once about this very file: a second try is the answer.
            let settled = refused.as_ref().is_some_and(|(_, asked)| *asked == disk);
            let why = match state {
                Known::Never => "you have not read it in this conversation",
                Known::Stale => "it was changed on disk after you read it (by the user, a formatter or a command)",
                Known::Current => "you have read only a part of it",
            };
            match text_file::decode(b) {
                Ok((old, enc)) => {
                    if let Some(line) = edit_match::omission(&content, "", &old).filter(|_| !meant) {
                        return stands_for(&line, content);
                    }
                    // (What it was shown as `�` it sends back as that.)
                    let whole = text_file::restored(&old, &content);
                    let (total, lost) = (old.lines().count(), lost_unseen(&old, &whole, &seen));
                    if !settled && (lost.len() > UNSEEN_LINES || lost.iter().map(|(_, l)| l.chars().count()).sum::<usize>() > UNSEEN_CHARS) {
                        let rows = lost_rows(&lost);
                        let call = json!({ "path": raw, "confirm": true });
                        let answer = err(&format!(
                            "{raw} exists already ({total} lines) and {why}. Nothing was written. {} lines you have not seen would be gone:\n{rows}\n\nYour text is kept. If those lines may go, call write_file with {call} and no content. To keep them, change only the part you mean with edit_file.",
                            lost.len()
                        ));
                        file_state::keep_refused(cx.reader, &path, content, disk);
                        return answer;
                    }
                    if state != Known::Current || !lost.is_empty() {
                        unseen = Some(if lost.is_empty() { format!("It replaced a file of {total} lines; {why}, but all of its lines are still there.") } else { format!("It replaced a file of {total} lines; {why}. These lines are gone:\n{}", lost_rows(&lost)) });
                    }
                    // Keep the file's own line breaks.
                    let text = if old.contains('\n') { edit_match::with_line_breaks(&whole, edit_match::line_break(&old)) } else { whole };
                    let enc = text_file::encoding_after(&path, &old, enc, &text, cx.scope);
                    old_text = old;
                    (text, enc)
                }
                Err(_) if state == Known::Current || settled => (content, text_file::Encoding::Utf8),
                Err(_) => {
                    let answer = err(&format!("{raw} exists already and is not a text file ({} bytes). Nothing was written, your text is kept. If the file may go, call write_file with {} and no content.", b.len(), json!({ "path": raw, "confirm": true })));
                    file_state::keep_refused(cx.reader, &path, content, disk);
                    return answer;
                }
            }
        }
        _ => {
            let text = text_file::breaks_for_new(&path, &content);
            let enc = text_file::encoding_for_new(&path, &text, cx.scope);
            (text, enc)
        }
    };
    if let Some(line) = edit_match::omission(&text, "", &old_text).filter(|_| !meant) {
        return stands_for(&line, text);
    }
    // A mark that was sent along is the one the file gets, not a change.
    let text = match encoding {
        text_file::Encoding::Utf8Bom if text.starts_with('\u{feff}') => text.trim_start_matches('\u{feff}').to_string(),
        _ => text,
    };
    // New text an old code page cannot hold: the whole file becomes what a new
    // one would be.
    let bytes = match text_file::encode(&text, encoding) {
        Ok(b) => b,
        Err(_) => text_file::encode(&text, text_file::encoding_for_new(&path, &text, cx.scope)).unwrap_or_else(|_| text.as_bytes().to_vec()),
    };
    let hash = file_state::hash(&bytes);
    if before.as_deref() == Some(&bytes[..]) {
        file_state::was_written(cx.reader, &path, hash);
        return ok(format!("{} already has exactly this content; nothing changed.", shown(cx.scope, &path)));
    }
    if let Err(e) = text_file::write_whole(&path, &bytes, before.as_deref()) {
        return later(&text_file::explain(&e), text, before.as_deref().map_or(0, file_state::hash));
    }
    file_state::was_written(cx.reader, &path, hash);
    let ev = file_edit(cx.call_id, "write_file", &path, &old_text, &text, !existed);
    let lines = text.lines().count();
    let mut said = if existed {
        format!("Wrote {} ({lines} lines, +{}/-{})", shown(cx.scope, &path), ev["added"], ev["deleted"])
    } else {
        format!("Created {} ({lines} lines)", shown(cx.scope, &path))
    };
    if let Some(n) = text_file::mark_note(&path, before.as_deref(), &bytes) {
        said.push_str(&format!(", {n}"));
    }
    if let Some(n) = text_file::signs_note(&old_text, &text) {
        said.push_str(&format!("\n({n})"));
    }
    if let Some(u) = unseen {
        said.push_str(&format!("\n{u}"));
    }
    let mut r = ok(said);
    r.file_edits.push(ev);
    r
}

pub fn edit_file(cx: &FileCtx, args: &Value) -> ToolExecutionResult {
    let Some(raw) = s(args, "path").filter(|p| !p.trim().is_empty()) else {
        return err("missing 'path'");
    };
    let (Some(old_s), Some(new_s)) = (s(args, "old_text"), s(args, "new_text")) else {
        return err("old_text and new_text are required");
    };
    // 0 is what models fill in for "none".
    let count = |key: &str| u(args, key).filter(|v| *v > 0).map(|v| v as usize);
    let pick = Pick { all: b(args, "replace_all"), occurrence: count("occurrence"), line: count("line_hint"), expected: count("expected_replacements"), ..Pick::default() };
    let path = match resolve_file(raw, cx.scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    if !path.exists() || (old_s.is_empty() && fs::metadata(&path).is_ok_and(|m| m.len() == 0)) {
        if old_s.is_empty() {
            return write_file(cx, &json!({ "path": raw, "content": new_s }));
        }
        return err(&not_found(raw, &path, cx.scope));
    }
    if old_s.is_empty() {
        return err("old_text must not be empty for an existing file; use write_file to replace a whole file");
    }
    if old_s == new_s {
        return err("new_text must differ from old_text");
    }
    let bytes = match text_file::read(&path) {
        Ok(b) => b,
        Err(e) => return err(&format!("failed to read {raw}: {}", text_file::explain(&e))),
    };
    let Ok((existing, encoding)) = text_file::decode(&bytes) else {
        return err(&format!("Cannot edit binary file {raw}"));
    };
    if let Some(line) = edit_match::omission(new_s, old_s, &existing) {
        return err(&super::patch::omission_error(raw, &line));
    }
    let edited = match edit_match::edit_text(&existing, old_s, new_s, raw, &pick) {
        Ok(e) => e,
        Err(e) => return err(&e),
    };
    let encoding = text_file::encoding_after(&path, &existing, encoding, &edited.text, cx.scope);
    let out = match text_file::encode(&edited.text, encoding) {
        Ok(b) => b,
        Err(e) => return err(&format!("{raw}: {e}")),
    };
    let was = file_state::hash(&bytes);
    let stale = file_state::known(cx.reader, &path, was) == Known::Stale;
    if let Err(e) = text_file::write_whole(&path, &out, Some(&bytes)) {
        return err(&format!("failed to save {raw}: {}", text_file::explain(&e)));
    }
    file_state::was_edited(cx.reader, &path, (&existing, was), (&edited.text, file_state::hash(&out)));
    let mut note = if edited.count == 1 { format!("1 replacement at line {}", edited.first_line) } else { format!("{} replacements", edited.count) };
    for n in edited.how.note().map(str::to_string).into_iter().chain(edited.note).chain(text_file::signs_note(&existing, &edited.text)).chain(edit_match::moved(&existing, &edited.text)) {
        note.push_str(&format!("; {n}"));
    }
    if stale {
        note.push_str("; the file had changed on disk since you last read it, and those changes are kept");
    }
    if let Some(n) = text_file::mark_note(&path, Some(&bytes), &out) {
        note.push_str(&format!("; now {n}"));
    }
    let mut said = format!("Updated {} ({note})", shown(cx.scope, &path));
    // What was written is not letter for letter what was sent, or stands among
    // lines the model does not know.
    if edited.how.rewrites() || stale {
        said.push_str(&format!("\nThe file now reads:\n{}", edit_match::numbered(&edited.text, edited.first_line, edited.now_to)));
    }
    let mut r = ok(said);
    r.file_edits.push(file_edit(cx.call_id, "edit_file", &path, &existing, &edited.text, false));
    r
}

/// Why text written under this name would be a file nobody can open, and how
/// such a file is made. (One that is text all the same may be changed.)
pub(super) fn no_text_format(raw: &str, path: &Path) -> Option<String> {
    let ext = docs::ext_of(path);
    let how = match ext.as_str() {
        "xlsx" | "xlsm" | "xls" | "ods" => "Write a .csv instead, or make the workbook with a program: python with openpyxl, or Excel through PowerShell.",
        "docx" | "doc" | "odt" => "Write a .md or .html instead, or make the document with a program: python with python-docx, or Word through PowerShell.",
        "pptx" | "ppt" | "odp" => "Write a .md or .html instead, or make the slides with a program: python with python-pptx, or PowerPoint through PowerShell.",
        "pdf" => "Write a .html or .md first and turn it into a PDF with a program (msedge --headless --print-to-pdf=out.pdf in.html).",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" => "Write a .svg instead, or draw the picture with a program: python with Pillow.",
        "zip" | "7z" | "rar" | "gz" | "tar" | "tgz" | "xz" => "Write the files themselves, then pack them with exec (Compress-Archive, tar).",
        "exe" | "dll" | "msi" | "sys" | "class" | "pyc" | "jar" | "mp3" | "wav" | "ogg" | "m4a" | "flac" | "mp4" | "avi" | "mkv" | "mov" | "ttf" | "otf" | "woff" | "woff2" | "sqlite" | "sqlite3" => "Such a file is made by a program.",
        _ => return None,
    };
    if text_file::read(path).is_ok_and(|b| !b.is_empty() && text_file::decode(&b).is_ok() && detect_image_mime(&b[..b.len().min(64)]).is_none()) {
        return None;
    }
    Some(format!("{raw} was not written: .{ext} is no text format, and a program could not open text under that name. {how}"))
}

// -------------------------------------------------------- what other chats have

/// Files that tools have made for a chat with other people in it, with its key: what a
/// helper or an MCP server makes is not found in the history ([`super::came_here`]), nor
/// is a recording that came into one ([`note_came`]).
static MADE: std::sync::Mutex<Vec<(String, PathBuf)>> = std::sync::Mutex::new(Vec::new());

/// Remembers what a tool of this chat has just made.
pub(crate) fn note_made(session_key: &str, name: &str, output: &str) {
    let mut files = if matches!(name, "generate_image" | "text_to_speech") { super::made(output) } else { Vec::new() };
    if name.starts_with("mcp_") {
        // (Pictures as `mcp::render_tool_result` stores them. A server may say anything
        // else, but nobody knows the names of those.)
        let said = serde_json::from_str::<Value>(output).unwrap_or_default();
        let paths = said["artifacts"].as_array().into_iter().flatten().filter_map(|a| a["path"].as_str());
        files.extend(paths.filter(|p| Path::new(p).file_name().is_some_and(|n| n.to_string_lossy().starts_with("img_"))).map(str::to_string));
    }
    remember(session_key, files.iter().map(Path::new));
}

/// Remembers a file that came into this chat although its message does not hold it: of a
/// recording only the words stand there.
pub(crate) fn note_came(session_key: &str, file: &Path) {
    remember(session_key, std::iter::once(file));
}

fn remember<'a>(session_key: &str, files: impl Iterator<Item = &'a Path>) {
    let mut all = MADE.lock().unwrap_or_else(|p| p.into_inner());
    all.extend(files.map(|p| (session_key.to_string(), crate::workspaces::canonical(p))));
    let extra = all.len().saturating_sub(500);
    all.drain(..extra);
}

/// Whether a tool has made `file` in this chat since PUNI was started, or it came into
/// it as a recording.
pub(crate) fn was_made(session_key: &str, file: &Path) -> bool {
    MADE.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|(key, made)| key == session_key && made == file)
}

/// Why a call does not get what it asks for in a chat with other people in it (a group,
/// somebody else's own). PUNI's media folder holds what every chat was sent, and what the
/// owner attaches may be read wherever it lies (`workspaces::read_roots`): such a chat
/// gets what came into it or was made in it, by its path, and no list of the others.
/// `places`: what its commands name.
pub(crate) async fn of_other_chats(cx: &super::ToolCtx<'_>, name: &str, args: &Value, places: Vec<PathBuf>) -> Option<String> {
    use crate::workspaces::{canonical, is_remote, path_is_within, resolve_read_path};
    let (media, outputs) = (canonical(&crate::config::media_dir()), canonical(&super::output::dir()));
    let mut asked: Vec<PathBuf> = Vec::new();
    let searches = matches!(name, "find_files" | "grep" | "search_content");
    if searches || matches!(name, "read_file" | "list_dir") {
        // (What lies in the chat's own folder is no matter of this.)
        let at = s(args, "path").filter(|p| !p.trim().is_empty()).unwrap_or(".");
        let given = resolve_read_path(at, cx.scope).ok();
        // A glob may name a folder of its own.
        let root = if searches { search_place(cx.scope, &with_stars(args)).ok().map(|(root, _)| root) } else { None };
        let root = root.filter(|r| !given.as_ref().is_some_and(|g| path_is_within(g, r)) && resolve_file(&clean_win_path(r), cx.scope).is_err());
        asked.extend(given.filter(|_| resolve_file(at, cx.scope).is_err()).into_iter().chain(root));
    }
    for p in places.iter().filter(|p| !is_remote(p)) {
        // (Of a path with wildcards the folder in front of them.)
        let fixed: PathBuf = p.components().take_while(|c| !c.as_os_str().to_string_lossy().contains(['*', '?'])).collect();
        let real = canonical(&fixed);
        if path_is_within(&media, &real) || path_is_within(&outputs, &real) {
            asked.push(real);
        }
    }
    if asked.is_empty() {
        return None;
    }
    // The other folders everybody may read (memory and plans: not a group, which was
    // refused before, `rules::net::run`). Outputs of tools have names nobody guesses:
    // they are only not listed.
    let ws = Path::new(&cx.cfg.agents.defaults.workspace);
    let open: Vec<PathBuf> = ["skills", "memory", "plans", "plugins"].iter().map(|d| ws.join(d)).chain(crate::skills::skill_dirs_of_other_clis()).map(|d| canonical(&d)).collect();
    asked.retain(|p| !open.iter().any(|d| path_is_within(d, p)) && !(p.is_file() && path_is_within(&outputs, p)));
    for p in asked {
        let shown = clean_win_path(&p);
        if p.is_dir() {
            return Some(format!("{shown} is not listed or searched in this chat: files of other chats lie there, too, and others than the owner read here. A file that came into this chat is opened by its own full path, as the message it came with gives it."));
        }
        if !was_made(cx.session_key, &p) && !super::came_here(cx.state, cx.session_key, cx.chat_id, &p).await && !drawn_here(cx, &p) {
            return Some(format!("{shown} is not opened in this chat: it did not come into it and was not made in it, and others than the owner read here. If the owner wants it used here, he can send it into this chat."));
        }
    }
    None
}

/// Whether this is a picture or a song Gemini Web has made with an answer in this chat
/// (`gemini_web::media_links`).
fn drawn_here(cx: &super::ToolCtx<'_>, file: &Path) -> bool {
    let theirs = crate::workspaces::canonical(&crate::config::media_dir().join("gemini_web"));
    let Some(name) = file.file_name().map(|n| n.to_string_lossy()).filter(|_| crate::workspaces::path_is_within(&theirs, file)) else { return false };
    let said = cx.state.db.lock().unwrap().get_messages(cx.session_key).unwrap_or_default();
    said.iter().any(|m| m.role == "assistant" && m.content.contains(&*name))
}

// ------------------------------------------------------------------- list_dir

pub fn list_dir(scope: &WorkspaceScope, args: &Value) -> ToolExecutionResult {
    let raw = s(args, "path").filter(|p| !p.trim().is_empty()).unwrap_or(".");
    let root = match crate::workspaces::resolve_read_path(raw, scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    if root.is_file() {
        return err(&format!("{raw} is a file; use read_file"));
    }
    if !root.is_dir() {
        return err(&format!("Folder not found: {raw}"));
    }
    let max = u(args, "max_entries").filter(|&m| m > 0).unwrap_or(200) as usize;
    let mut items: Vec<String> = Vec::new();
    let mut hidden: Vec<String> = Vec::new();
    // What the project's `.gitignore` names is no build's work by that alone:
    // the data and the logs of a project stand there, too.
    let mut ignored: Vec<String> = Vec::new();
    let mut more = false;
    if b(args, "recursive") {
        let mut all = walk(&root, Leave::Ignored, &[]);
        for e in all.by_ref() {
            if items.len() >= max {
                more = true;
                break;
            }
            let r = rel(&root, &e.path);
            items.push(if e.is_dir { format!("{r}/") } else { r });
        }
        hidden = all.left_out.iter().map(|p| format!("{}/", rel(&root, p))).collect();
        ignored = all.ignored.iter().map(|(e, _)| format!("{}{}", rel(&root, &e.path), if e.is_dir { "/" } else { "" })).collect();
    } else {
        let Ok(rd) = fs::read_dir(&root) else {
            return err("failed to read directory");
        };
        let mut all: Vec<(bool, String)> = Vec::new();
        for e in rd.flatten() {
            let (dir, name) = (e.file_type().map(|t| t.is_dir()).unwrap_or(false), e.file_name().to_string_lossy().to_string());
            if dir && (tool_dir(&name) || OUTPUT_DIRS.contains(&name.as_str())) {
                hidden.push(format!("{name}/"));
            } else {
                all.push((dir, name));
            }
        }
        all.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        more = all.len() > max;
        items = all.into_iter().take(max).map(|(d, n)| if d { format!("{n}/") } else { n }).collect();
    }
    let mut out = if items.is_empty() { format!("(Empty directory: {raw})") } else { items.join("\n") };
    if more {
        out.push_str(&format!("\n\n(Showing first {max} entries; raise max_entries to see more.)"));
    }
    if !hidden.is_empty() {
        hidden.sort();
        out.push_str(&format!("\n\n(There but not listed: {})", some_of(&hidden)));
    }
    if !ignored.is_empty() {
        out.push_str(&format!("\n\n(Not listed, because .gitignore names them: {}. list_dir of such a folder, or find_files with include_ignored=true, shows what is there.)", some_of(&ignored)));
    }
    ok(out)
}

// ------------------------------------------------------------ glob and types

/// Compile a root-relative glob (`src/**/*.{ts,tsx}`; a bare `*.py` matches
/// at any depth) into a case-insensitive regex over `/`-separated paths.
pub fn glob_regex(glob: &str) -> Option<Regex> {
    let g = glob.trim().replace('\\', "/");
    let g = g.trim_start_matches("./");
    if g.is_empty() {
        return None;
    }
    let anchored_any_depth = !g.contains('/');
    let mut re = String::from("^");
    if anchored_any_depth {
        re.push_str("(?:.*/)?");
    }
    let chars: Vec<char> = g.chars().collect();
    let mut i = 0;
    let mut in_brace = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' if chars.get(i + 1) == Some(&'*') => {
                if chars.get(i + 2) == Some(&'/') {
                    re.push_str("(?:.*/)?");
                    i += 3;
                    continue;
                }
                re.push_str(".*");
                i += 2;
                continue;
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '{' => {
                in_brace = true;
                re.push_str("(?:");
            }
            '}' if in_brace => {
                in_brace = false;
                re.push(')');
            }
            ',' if in_brace => re.push('|'),
            '[' => {
                // One of these characters, up to the closing bracket; or that
                // very name: `app/[id]/page.tsx` is a folder of Next.js.
                if let Some(end) = chars[i + 1..].iter().position(|&c| c == ']').filter(|e| *e > 0) {
                    let class: String = chars[i + 1..i + 1 + end].iter().collect();
                    let (not, one_of) = class.strip_prefix(['!', '^']).map_or(("", class.as_str()), |c| ("^", c));
                    let one_of: String = one_of.chars().flat_map(|c| ['\\'].into_iter().filter(move |_| "\\[]&~^".contains(c)).chain([c])).collect();
                    let name = regex::escape(&format!("[{class}]"));
                    // (`[user-id]` runs backwards: that can only be the name.)
                    let set = format!("[{not}{one_of}]");
                    re.push_str(&if one_of.is_empty() || regex::Regex::new(&set).is_err() { name } else { format!("(?:{set}|{name})") });
                    i += end + 2;
                    continue;
                }
                re.push_str("\\[");
            }
            _ => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    RegexBuilder::new(&re).case_insensitive(true).build().ok()
}

fn type_exts(t: &str) -> Vec<&'static str> {
    let t = t.trim().trim_start_matches('.').to_ascii_lowercase();
    let list: &[&str] = match t.as_str() {
        "py" | "python" => &["py", "pyi", "pyw"],
        "ts" | "typescript" => &["ts", "tsx", "mts", "cts"],
        "js" | "javascript" => &["js", "jsx", "mjs", "cjs"],
        "rs" | "rust" => &["rs"],
        "md" | "markdown" => &["md", "markdown", "mdx"],
        "c" => &["c", "h"],
        "cpp" | "c++" => &["cpp", "cc", "cxx", "hpp", "hh", "hxx", "h"],
        "cs" | "csharp" => &["cs"],
        "go" => &["go"],
        "java" => &["java"],
        "kt" | "kotlin" => &["kt", "kts"],
        "html" => &["html", "htm"],
        "css" => &["css", "scss", "sass", "less"],
        "json" => &["json", "jsonc", "json5"],
        "yaml" | "yml" => &["yaml", "yml"],
        "toml" => &["toml"],
        "xml" => &["xml"],
        "sh" | "shell" => &["sh", "bash", "zsh"],
        "ps" | "ps1" | "powershell" => &["ps1", "psm1", "psd1"],
        "txt" | "text" => &["txt"],
        "sql" => &["sql"],
        "php" => &["php"],
        "rb" | "ruby" => &["rb"],
        "swift" => &["swift"],
        "vue" => &["vue"],
        "svelte" => &["svelte"],
        "csv" => &["csv", "tsv"],
        "pdf" => &["pdf"],
        "docx" => &["docx"],
        "xlsx" => &["xlsx"],
        "pptx" => &["pptx"],
        _ => return vec![Box::leak(t.into_boxed_str())],
    };
    list.to_vec()
}

/// The single patterns of a `glob` argument: `*.ts,*.tsx`, `*.ts *.tsx` and
/// `*.ts|*.tsx` are lists, the commas of `{a,b}` are not, and neither are the
/// blanks of a folder's name.
fn glob_list(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth <= 0 && matches!(c, ',' | '|' | '\n') {
            parts.push(String::new());
        } else if let Some(p) = parts.last_mut() {
            p.push(c);
        }
    }
    let wild = |p: &str| p.contains(['*', '?', '{']) || p.starts_with('!');
    parts
        .iter()
        .flat_map(|p| {
            let words: Vec<&str> = p.split_whitespace().collect();
            if words.len() > 1 && words.iter().all(|w| wild(w)) { words } else { vec![p.trim()] }
        })
        .filter(|p| !p.is_empty())
        .map(|p| if p.ends_with(['/', '\\']) { format!("{p}**") } else { p.to_string() })
        .collect()
}

struct PathFilter {
    include: Vec<Regex>,
    exclude: Vec<Regex>,
    exts: Option<Vec<&'static str>>,
    /// Folders the globs name: they are searched even if such a folder is
    /// usually left out.
    named: Vec<String>,
    /// The globs seen from a folder further up (`src/*.rs` asked for in `src`):
    /// what stands in front of the path then.
    bases: Vec<String>,
}

/// Which way a path fits a filter.
#[derive(Clone, Copy, PartialEq)]
enum Fit {
    No,
    /// Only with the globs read from further up.
    FromAbove,
    Yes,
}

impl PathFilter {
    fn matches(&self, rel_path: &str, path: &Path) -> Fit {
        let rel_path = &*composed(rel_path);
        if let Some(exts) = &self.exts {
            let e = docs::ext_of(path);
            if !exts.iter().any(|x| *x == e) {
                return Fit::No;
            }
        }
        if self.exclude.iter().any(|g| g.is_match(rel_path)) {
            return Fit::No;
        }
        let fits = |p: &str| self.include.iter().any(|g| g.is_match(p));
        if self.include.is_empty() || fits(rel_path) {
            Fit::Yes
        } else if self.bases.iter().any(|b| fits(&format!("{b}/{rel_path}"))) {
            Fit::FromAbove
        } else {
            Fit::No
        }
    }

    /// What was asked for, for an answer without results.
    fn told(args: &Value) -> String {
        let quoted = |k: &str| s(args, k).filter(|v| !v.trim().is_empty()).map(|v| format!("{k} '{v}'"));
        [quoted("query"), quoted("glob"), quoted("type")].into_iter().flatten().collect::<Vec<_>>().join(" and ")
    }
}

/// Where a search runs and for which files. A glob may be written as a full
/// path or begin with `..`: the part of it without wildcards is a folder like
/// `path`, and only the rest is a pattern.
fn search_place(scope: &WorkspaceScope, args: &Value) -> Result<(PathBuf, PathFilter), String> {
    let mut raw = s(args, "path").map(str::trim).filter(|p| !p.is_empty()).unwrap_or(".");
    let mut globs = glob_list(s(args, "glob").unwrap_or(""));
    // A pattern where the folder belongs.
    if raw.contains('*') && globs.is_empty() {
        globs = glob_list(raw);
        raw = ".";
    }
    let resolve = |p: &str| crate::workspaces::resolve_read_path(p, scope).map_err(|(_, msg)| msg);
    let mut root = resolve(raw)?;
    if !root.exists() {
        return Err(not_found(raw, &root, scope));
    }
    let alone = globs.iter().filter(|g| !g.starts_with('!')).count() == 1;
    let mut filter = PathFilter { include: Vec::new(), exclude: Vec::new(), exts: None, named: Vec::new(), bases: Vec::new() };
    for g in &globs {
        let (not, g) = g.strip_prefix('!').map_or((false, g.as_str()), |r| (true, r));
        let mut pattern = composed(&crate::workspaces::native_path(g)).replace('\\', "/");
        if Path::new(&pattern).is_absolute() || pattern.split('/').any(|p| p == "..") {
            let parts: Vec<&str> = pattern.split('/').collect();
            let fixed = parts.iter().position(|p| p.contains(['*', '?', '{', '['])).unwrap_or(parts.len() - 1);
            let (folder, rest) = (format!("{}/", parts[..fixed].join("/")), parts[fixed..].join("/"));
            let full = if Path::new(&folder).is_absolute() { folder } else { Path::new(&clean_win_path(&root)).join(folder).to_string_lossy().to_string() };
            let folder = resolve(&full)?;
            if crate::workspaces::path_is_within(&root, &folder) {
                let below = rel(&root, &folder);
                pattern = if below.is_empty() { rest } else { format!("{below}/{rest}") };
            } else if alone && !not {
                if !folder.is_dir() {
                    return Err(format!("Folder not found: {full}"));
                }
                (root, pattern) = (folder, rest);
            } else {
                return Err(format!("the glob '{g}' lies outside of the folder searched ({}): give its folder in path", clean_win_path(&root)));
            }
        }
        if !not {
            filter.named.extend(pattern.split('/').filter(|p| !p.contains(['*', '?', '{', '['])).map(str::to_string));
        }
        let re = glob_regex(&pattern).ok_or_else(|| format!("invalid glob '{g}'"))?;
        if not { filter.exclude.push(re) } else { filter.include.push(re) }
    }
    filter.exts = s(args, "type").filter(|t| !t.trim().is_empty()).map(|t| t.split([',', ' ', '|']).filter(|t| !t.is_empty()).flat_map(type_exts).collect());
    let project = fs::canonicalize(&scope.project_path).unwrap_or_else(|_| PathBuf::from(&scope.project_path));
    if let Some(name) = root.file_name() {
        filter.bases.push(name.to_string_lossy().to_string());
    }
    if root != project && crate::workspaces::path_is_within(&project, &root) {
        filter.bases.push(rel(&project, &root));
    }
    Ok((root, filter))
}

pub struct Entry {
    pub path: PathBuf,
    pub is_dir: bool,
    /// A link to a file or a folder somewhere else (never `is_dir`).
    pub is_link: bool,
}

/// What a walk leaves out.
#[derive(Clone, Copy, PartialEq)]
pub enum Leave {
    /// Folders of tools and builds, and what the project's `.gitignore` names.
    Ignored,
    /// Only the folders of tools and builds.
    Output,
    /// Nothing but `.git`.
    Nothing,
}

/// Everything below `root`, folders before their contents, in name order.
/// Links are not followed.
pub struct Walk {
    /// Entries still to give out, the next one last; and whether they lie in a
    /// repository, whose `.gitignore` then speaks for folders like `build`.
    stack: Vec<(Entry, bool)>,
    leave: Leave,
    ignore: Option<Ignore>,
    named: Vec<String>,
    /// Folders that were passed over by their name.
    pub left_out: Vec<PathBuf>,
    /// What `.gitignore` kept out: files, and folders without what is in them.
    ignored: Vec<(Entry, bool)>,
}

/// `named`: folders to go into whatever their name is.
pub fn walk(root: &Path, leave: Leave, named: &[String]) -> Walk {
    let ignore = (leave == Leave::Ignored).then(|| Ignore::for_walk(root));
    let mut w = Walk { stack: Vec::new(), leave, ignore, named: named.to_vec(), left_out: Vec::new(), ignored: Vec::new() };
    w.open(root, crate::coding::project::git_root(root).is_some());
    w
}

impl Walk {
    /// Goes on with what `.gitignore` kept out, the folders of tools and builds
    /// aside, which are named in `left_out`.
    fn then_ignored(self) -> Walk {
        let mut next = Walk { stack: Vec::new(), leave: Leave::Output, ignore: None, named: self.named, left_out: self.left_out, ignored: Vec::new() };
        for (e, in_repo) in self.ignored.into_iter().rev() {
            let name = e.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if e.is_dir && made_by_tools(&name) && !next.named.contains(&name) {
                next.left_out.push(e.path);
            } else {
                next.stack.push((e, in_repo));
            }
        }
        next
    }

    fn is_over(&self) -> bool {
        self.stack.is_empty()
    }

    fn open(&mut self, dir: &Path, in_repo: bool) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let in_repo = in_repo || dir.join(".git").exists();
        let mut items: Vec<(Entry, bool)> = Vec::new();
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            let (path, is_dir, is_link) = (e.path(), t.is_dir(), t.is_symlink());
            if is_dir {
                let name = e.file_name().to_string_lossy().to_string();
                let output = OUTPUT_DIRS.contains(&name.as_str());
                let left = match self.leave {
                    Leave::Nothing => name == ".git",
                    Leave::Ignored => tool_dir(&name) || output && (!in_repo || marked_as_output(&path)),
                    Leave::Output => tool_dir(&name) || output,
                };
                if left && !self.named.contains(&name) {
                    if name != ".git" {
                        self.left_out.push(path);
                    }
                    continue;
                }
            }
            let out = self.ignore.as_ref().is_some_and(|i| i.ignored(&path, is_dir));
            let to = if out { &mut self.ignored } else { &mut items };
            to.push((Entry { path, is_dir, is_link }, in_repo));
        }
        items.sort_by(|a, b| b.0.path.cmp(&a.0.path));
        self.stack.extend(items);
    }
}

impl Iterator for Walk {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        let (e, in_repo) = self.stack.pop()?;
        if e.is_dir {
            if let Some(i) = self.ignore.as_mut() {
                i.enter(&e.path);
            }
            self.open(&e.path, in_repo);
        }
        Some(e)
    }
}

/// "a/, b/ and 7 more".
fn some_of(names: &[String]) -> String {
    let shown = names[..names.len().min(6)].join(", ");
    if names.len() > 6 { format!("{shown} and {} more", names.len() - 6) } else { shown }
}

/// What a search without results has to add: where it did not look.
fn not_searched(left_out: &[PathBuf], base: &Path) -> String {
    if left_out.is_empty() {
        return String::new();
    }
    let names: Vec<String> = left_out.iter().map(|p| format!("{}/", rel(base, p))).collect();
    format!("\n(Not searched: {}. Name such a folder in path, or set include_ignored=true.)", some_of(&names))
}

/// What the paths in an answer are relative to: the working folder, so that
/// they can be used as they are; for a search elsewhere the folder searched,
/// which is said then.
fn paths_from(scope: &WorkspaceScope, root: &Path) -> (PathBuf, Option<String>) {
    let project = fs::canonicalize(&scope.project_path).unwrap_or_else(|_| PathBuf::from(&scope.project_path));
    if crate::workspaces::path_is_within(&project, root) {
        return (project, None);
    }
    let base = if root.is_file() { root.parent().unwrap_or(root) } else { root };
    (base.to_path_buf(), Some(format!("(paths are relative to {})", clean_win_path(base))))
}

fn paginate_note(more: bool, limit: usize, offset: usize, returned: usize) -> Option<String> {
    if more {
        Some(format!("(pagination: limit={limit}, offset={offset}; use offset={} to continue)", offset + returned))
    } else if offset > 0 && returned > 0 {
        Some(format!("(pagination: offset={offset})"))
    } else {
        None
    }
}

/// As many of these lines as fit into `room` characters, at least one.
fn page_of(rows: impl Iterator<Item = String>, room: usize) -> Vec<String> {
    let mut left = room;
    let mut out = Vec::new();
    for r in rows {
        let size = r.chars().count() + 1;
        if size > left && !out.is_empty() {
            break;
        }
        left = left.saturating_sub(size);
        out.push(r);
    }
    out
}

// ----------------------------------------------------------------- find_files

/// `{"query": "*.py"}`: there is a star in no name, so it is a pattern.
fn with_stars(args: &Value) -> Value {
    let mut out = args.clone();
    let query = s(args, "query").unwrap_or("");
    let (wild, words): (Vec<&str>, Vec<&str>) = query.split_whitespace().partition(|w| w.trim_end_matches('?').contains(['*', '?']));
    if !wild.is_empty() && s(args, "glob").is_none_or(|g| g.trim().is_empty()) {
        out["glob"] = json!(wild.join(","));
        out["query"] = json!(words.join(" "));
    }
    out
}

/// `room`: characters the answer may have.
pub fn find_files(scope: &WorkspaceScope, args: &Value, room: usize) -> ToolExecutionResult {
    /// So much is looked at before a search says that the folder is too large.
    const MOST: (usize, u64) = (500_000, 30);
    let args = &with_stars(args);
    let (root, filter) = match search_place(scope, args) {
        Ok(p) => p,
        Err(e) => return err(&e),
    };
    if !root.is_dir() {
        return err(&format!("Not a directory: {}", s(args, "path").unwrap_or(".")));
    }
    let (base, base_note) = paths_from(scope, &root);
    let terms: Vec<String> = s(args, "query").unwrap_or("").split_whitespace().map(|t| composed(t).to_lowercase().replace('\\', "/")).collect();
    let include_dirs = b(args, "include_dirs");
    let by_modified = s(args, "sort") == Some("modified");
    let limit = u(args, "head_limit").map(|v| v as usize).unwrap_or(200);
    let offset = u(args, "offset").unwrap_or(0) as usize;
    let (mut looked, mut left_out, mut stopped) = (0usize, Vec::new(), false);
    let started = std::time::Instant::now();
    let mut collect = |mut all: Walk| {
        let mut found: [Vec<(String, std::time::SystemTime)>; 2] = Default::default();
        for e in all.by_ref() {
            if looked >= MOST.0 || started.elapsed().as_secs() > MOST.1 {
                stopped = true;
                break;
            }
            looked += 1;
            if e.is_dir && !include_dirs {
                continue;
            }
            let r = rel(&root, &e.path);
            let lower = composed(&r).to_lowercase();
            let fit = filter.matches(&r, &e.path);
            if fit == Fit::No || !terms.iter().all(|t| lower.contains(t.as_str())) {
                continue;
            }
            let mt = if by_modified { fs::metadata(&e.path).ok().and_then(|m| m.modified().ok()).unwrap_or(std::time::UNIX_EPOCH) } else { std::time::UNIX_EPOCH };
            let r = rel(&base, &e.path);
            found[usize::from(fit == Fit::FromAbove)].push((if e.is_dir { format!("{r}/") } else { r }, mt));
        }
        let rest = all.then_ignored();
        left_out.clone_from(&rest.left_out);
        let [exact, from_above] = found;
        (if exact.is_empty() { from_above } else { exact }, rest)
    };
    let ignored_too = b(args, "include_ignored");
    let (mut found, rest) = collect(walk(&root, if ignored_too { Leave::Nothing } else { Leave::Ignored }, &filter.named));
    let mut note = "";
    if found.is_empty() && !rest.is_over() {
        // Better an ignored file than "not there".
        found = collect(rest).0;
        if !found.is_empty() {
            note = "\n\n(These are files the project's .gitignore excludes; nothing else matches.)";
        }
    }
    if by_modified {
        found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    } else {
        found.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    }
    let stopped = if stopped { format!("\n\n(Stopped after {looked} entries: the folder is large, and this is not all of it. Name a folder further down in path.)") } else { String::new() };
    if found.is_empty() {
        let asked = PathFilter::told(args);
        let asked = if asked.is_empty() { String::new() } else { format!(" for {asked}") };
        return ok(format!("No files found{asked} in {} ({looked} entries looked at).{}{stopped}", clean_win_path(&root), not_searched(&left_out, &base)));
    }
    let take = if limit == 0 { usize::MAX } else { limit };
    let page = page_of(found.iter().skip(offset).take(take).map(|(p, _)| p.clone()), room.min(MAX_RESULT_CHARS));
    let more = offset + page.len() < found.len();
    let mut out = page.join("\n");
    if let Some(n) = paginate_note(more, limit, offset, page.len()) {
        out.push_str(&format!("\n\n{n}"));
    }
    if more {
        out.push_str(&format!(" ({} in all)", found.len()));
    }
    out.push_str(note);
    out.extend(base_note.map(|n| format!("\n\n{n}")));
    out.push_str(&stopped);
    ok(out)
}

// ----------------------------------------------------------------------- grep

struct Line {
    no: usize,
    locator: String,
    text: String,
}

/// Lines of a searchable file: plain text, or extracted PDF/Office text, and
/// what of a document is not among them (else empty). Of a PDF at most
/// `max_pages` are read, and none more after `until`.
fn searchable_lines(path: &Path, pages: Option<&str>, max_pages: usize, until: Instant) -> Result<Option<(Vec<Line>, String)>, String> {
    let ext = docs::ext_of(path);
    if ext == "pdf" {
        let (texts, total) = docs::pdf_page_texts(path, pages, max_pages, until)?;
        let (first, last) = (texts.first().map_or(1, |t| t.0 + 1), texts.last().map_or(0, |t| t.0 + 1));
        let missing = if last < total && (pages.is_none() || Instant::now() > until) {
            format!("only pages {first}-{last} of {total} were searched; pages='{}-{}' goes on", last + 1, (last + MAX_GREP_PDF_PAGES).min(total))
        } else {
            String::new()
        };
        let mut out = Vec::new();
        let mut no = 0;
        for (idx, body) in texts {
            for (j, l) in body.lines().enumerate() {
                no += 1;
                out.push(Line { no, locator: format!("page={},line={}", idx + 1, j + 1), text: l.to_string() });
            }
        }
        return Ok(Some((out, missing)));
    }
    if docs::is_office(&ext) {
        let all = docs::office_lines(path)?;
        let missing = all.iter().filter(|l| l.locator == docs::INCOMPLETE).map(|l| l.front.trim_matches(['(', ')'])).collect::<Vec<_>>().join("; ");
        return Ok(Some((all.into_iter().enumerate().filter(|(_, l)| l.front.is_empty() || !l.text.is_empty()).map(|(i, l)| Line { no: i + 1, locator: l.locator, text: l.text }).collect(), missing)));
    }
    let Ok(bytes) = fs::read(path) else { return Ok(None) };
    if detect_image_mime(&bytes[..bytes.len().min(64)]).is_some() {
        return Ok(None);
    }
    match decode_text(&bytes) {
        Ok(t) => Ok(Some((t.lines().enumerate().map(|(i, l)| Line { no: i + 1, locator: String::new(), text: l.to_string() }).collect(), String::new()))),
        Err(_) => Ok(None),
    }
}

/// A long line cut around its first match, so the match stays visible.
fn around_match(text: &str, re: &Regex, is_match: bool) -> String {
    let n = text.chars().count();
    if n <= GREP_LINE_CHARS {
        return text.to_string();
    }
    let at = if is_match { re.find(text).map(|m| text[..m.start()].chars().count()).unwrap_or(0) } else { 0 };
    let from = at.saturating_sub(GREP_LINE_CHARS / 3);
    let cut: String = text.chars().skip(from).take(GREP_LINE_CHARS).collect();
    format!("{}{cut}… [line of {n} characters]", if from > 0 { "…" } else { "" })
}

fn fmt_line(l: &Line, re: &Regex, is_match: bool) -> String {
    let marker = if is_match { '>' } else { ' ' };
    let coord = if l.locator.is_empty() { l.no.to_string() } else { format!("{} [{}]", l.no, l.locator) };
    format!("{marker} {coord}| {}", around_match(&l.text, re, is_match))
}

/// Lines shown around a match when the model does not say: plenty for a few
/// matches, none when there are many.
fn default_context(matches: usize) -> usize {
    match matches {
        0..=8 => 5,
        9..=25 => 2,
        _ => 0,
    }
}

/// What a line, or with `across` the whole text, has to match.
struct Matcher {
    re: Regex,
    across: bool,
}

impl Matcher {
    /// `multiline`: as `rg -U --multiline-dotall`, over the whole text.
    fn new(pattern: &str, literal: bool, ignore_case: bool, multiline: bool) -> Result<Self, regex::Error> {
        // Lines are looked at one by one: a pattern with a line break in it
        // needs the text around them.
        let across = pattern.contains('\n') || !literal && (multiline || ["\\n", "(?s", r"[\s\S]", r"[\S\s]", r"[\w\W]", r"[\d\D]"].iter().any(|m| pattern.contains(m)));
        let text = if literal { regex::escape(pattern) } else { pattern.to_string() };
        // (The lines are composed as well, see `Scan::lines`.)
        let text = composed(&text);
        let re = RegexBuilder::new(&text).case_insensitive(ignore_case).multi_line(across).dot_matches_new_line(multiline && !literal).size_limit(10 << 20).build()?;
        Ok(Self { re, across })
    }

    /// First and last line (0-based) of every match; a line counts once.
    fn find(&self, lines: &[Line]) -> Vec<(usize, usize)> {
        if !self.across {
            return lines.iter().enumerate().filter(|(_, l)| self.re.is_match(&l.text)).map(|(i, _)| (i, i)).collect();
        }
        let text = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        let line_at = |byte: usize| starts.partition_point(|s| *s <= byte) - 1;
        let mut out: Vec<(usize, usize)> = Vec::new();
        for m in self.re.find_iter(&text) {
            let from = line_at(m.start());
            if out.last().is_none_or(|l| l.0 < from) {
                out.push((from, line_at(m.end().saturating_sub(1).max(m.start()))));
            }
        }
        out
    }
}

/// `TODO\|FIXME`, the way `grep` without -E writes "or", as a regex; the second
/// reading also takes `\(`, `\)`, `\+`, `\?`, `\{` and `\}` the way it does.
fn from_basic(pattern: &str) -> [String; 2] {
    let read = |special: &str| {
        let mut out = String::new();
        let mut chars = pattern.chars().peekable();
        while let Some(c) = chars.next() {
            match chars.peek() {
                Some(next) if c == '\\' && special.contains(*next) => out.extend(chars.next()),
                Some(_) if c == '\\' => {
                    out.push(c);
                    out.extend(chars.next());
                }
                _ => out.push(c),
            }
        }
        out
    };
    [read("|"), read("|()+?{}")]
}

/// A file with its matches.
type Hits = Vec<(PathBuf, Vec<(usize, usize)>)>;

/// One search through a folder or a file.
struct Scan<'a> {
    scope: &'a WorkspaceScope,
    root: &'a Path,
    /// What the paths in the answer start from.
    base: PathBuf,
    filter: &'a PathFilter,
    pages: Option<&'a str>,
    /// Matches (or files) that are enough.
    enough: usize,
    by_file: bool,
    started: std::time::Instant,
    timed_out: bool,
    searched: usize,
    binary: usize,
    large: usize,
    document_error: Option<String>,
    /// Documents that were not searched to their end, and what is missing.
    in_part: Vec<String>,
    left_out: Vec<PathBuf>,
    /// What `.gitignore` kept out of the last run.
    ignored: Option<Walk>,
    /// Files the owner's rules keep closed, and how many were passed over.
    /// They are counted whether they would match or not: anything else would
    /// give away what is in them.
    closed: Option<&'a Closed>,
    held: usize,
    /// Links that were passed over: they lead to where this chat may not read.
    outside: usize,
}

impl Scan<'_> {
    /// The matches of each way to read the pattern. A later one counts only
    /// where those before it find nothing, but all are looked for at once: a
    /// folder is read one time.
    fn run(&mut self, ways: &[Matcher], leave: Leave) -> Vec<Hits> {
        if self.root.is_file() {
            let mut hits: Vec<Hits> = ways.iter().map(|_| Hits::new()).collect();
            self.look(self.root, ways, &mut hits);
            return hits;
        }
        self.go(walk(self.root, leave, &self.filter.named), ways)
    }

    /// ... in what `.gitignore` kept out of [`Self::run`].
    fn run_ignored(&mut self, ways: &[Matcher]) -> Vec<Hits> {
        self.ignored.take().map(|rest| self.go(rest, ways)).unwrap_or_default()
    }

    fn go(&mut self, mut all: Walk, ways: &[Matcher]) -> Vec<Hits> {
        let mut hits: Vec<Hits> = ways.iter().map(|_| Hits::new()).collect();
        let mut seen = 0;
        // Files that fit only when the globs are read from further up.
        let mut others: Vec<PathBuf> = Vec::new();
        let looked = |s: &Self| s.searched + s.binary + s.large + s.held;
        let before = looked(self);
        for e in all.by_ref().filter(|e| !e.is_dir) {
            let fit = self.filter.matches(&rel(self.root, &e.path), &e.path);
            if fit != Fit::No && e.is_link && self.leads_out(&e.path) {
                self.outside += 1;
                continue;
            }
            match fit {
                Fit::No => continue,
                Fit::FromAbove => others.push(e.path),
                Fit::Yes => seen += self.look(&e.path, ways, &mut hits),
            }
            if self.timed_out || seen > self.enough {
                break;
            }
        }
        let rest = all.then_ignored();
        self.left_out.clone_from(&rest.left_out);
        self.ignored = Some(rest).filter(|r| !r.is_over());
        if looked(self) == before {
            for path in others {
                seen += self.look(&path, ways, &mut hits);
                if self.timed_out || seen > self.enough {
                    break;
                }
            }
        }
        hits
    }

    /// Whether `read_file` would refuse what this link leads to. (Asked for links
    /// only: to find out where a file really lies takes longer than to read it.)
    fn leads_out(&self, link: &Path) -> bool {
        use crate::workspaces::{canonical, resolve_read_path};
        self.scope.restrict_to_workspace && resolve_read_path(&clean_win_path(&canonical(link)), self.scope).is_err()
    }

    /// Searches one file; returns by how much `enough` came nearer.
    fn look(&mut self, path: &Path, ways: &[Matcher], hits: &mut [Hits]) -> usize {
        if self.started.elapsed() > SEARCH_TIME {
            self.timed_out = true;
            return 0;
        }
        if self.closed.is_some_and(|c| c.holds(path)) {
            self.held += 1;
            return 0;
        }
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        // (A file that was named is worth the time.)
        if size > if docs::is_document(&docs::ext_of(path)) || self.root == path { MAX_FILE_BYTES } else { 20 * 1024 * 1024 } {
            self.large += 1;
            return 0;
        }
        let lines = match self.lines(path, self.started + SEARCH_TIME) {
            Ok(Some((l, missing))) => {
                if !missing.is_empty() {
                    self.in_part.push(format!("({}: {missing})", rel(&self.base, path)));
                }
                l
            }
            Ok(None) => {
                self.binary += 1;
                return 0;
            }
            Err(e) => {
                let e = format!("{}: {e}", rel(&self.base, path));
                self.document_error.get_or_insert(e);
                return 0;
            }
        };
        self.searched += 1;
        for (i, way) in ways.iter().enumerate() {
            if hits[..i].iter().any(|h| !h.is_empty()) {
                break;
            }
            let found = way.find(&lines);
            if !found.is_empty() {
                let n = if self.by_file { 1 } else { found.len() };
                hits[i].push((path.to_path_buf(), found));
                return if i == 0 { n } else { 0 };
            }
        }
        0
    }

    fn lines(&self, path: &Path, until: Instant) -> Result<Option<(Vec<Line>, String)>, String> {
        // (Of a file that was named every page is worth the time.)
        let max_pages = if self.root == path { usize::MAX } else { MAX_GREP_PDF_PAGES };
        let mut found = searchable_lines(path, self.pages.filter(|_| docs::ext_of(path) == "pdf"), max_pages, until)?;
        for l in found.iter_mut().flat_map(|(lines, _)| lines) {
            if let std::borrow::Cow::Owned(text) = composed(&l.text) {
                l.text = text;
            }
        }
        Ok(found)
    }
}

/// `room`: characters the answer may have. `closed`: files the owner's rules
/// keep closed, which are not looked into.
pub fn grep(scope: &WorkspaceScope, args: &Value, room: usize, closed: Option<&Closed>) -> ToolExecutionResult {
    let Some(pattern) = s(args, "pattern").filter(|p| !p.is_empty()) else {
        return err("missing 'pattern'");
    };
    let (root, filter) = match search_place(scope, args) {
        Ok(p) => p,
        Err(e) => return err(&e),
    };
    let (literal, ignore_case, multiline) = (b(args, "fixed_strings"), b(args, "case_insensitive"), b(args, "multiline"));
    let mut notes = Vec::new();
    // The ways to read the pattern, each with what is said when it is the one.
    let mut ways: Vec<(Matcher, String)> = Vec::new();
    match Matcher::new(pattern, literal, ignore_case, multiline) {
        Ok(m) => {
            ways.push((m, String::new()));
            if !literal && pattern.contains(r"\|") {
                ways.extend(from_basic(pattern).into_iter().filter_map(|read| Some((Matcher::new(&read, false, ignore_case, multiline).ok()?, format!("(the pattern was read as {read}: in this syntax | is \"or\" and \\| a plain bar)")))));
            }
            // `fn total(a: u8)`, `items[0]`, `C:\temp`: code copied as it is.
            if !literal && regex::escape(pattern) != pattern {
                ways.extend(Matcher::new(pattern, true, ignore_case, false).ok().map(|m| (m, "(as a regex the pattern matches nothing; it was found as plain text, as with fixed_strings=true)".to_string())));
            }
        }
        Err(e) => {
            // "foo(" or "[x".
            let Ok(m) = Matcher::new(pattern, true, ignore_case, false) else { return err(&format!("invalid regex: {e}")) };
            let why = e.to_string();
            let why = why.lines().last().unwrap_or("").trim().trim_start_matches("error: ").to_string();
            notes.push(format!("(the pattern is not a valid regex ({why}); searched for it as plain text)"));
            ways.push((m, String::new()));
        }
    }
    let (ways, said): (Vec<Matcher>, Vec<String>) = ways.into_iter().unzip();
    let mode = s(args, "output_mode").unwrap_or("content");
    let limit = u(args, "head_limit").map(|v| v as usize).unwrap_or(250);
    let take = if limit == 0 { usize::MAX } else { limit };
    let offset = u(args, "offset").unwrap_or(0) as usize;
    let (base, base_note) = paths_from(scope, &root);
    let mut scan = Scan {
        scope,
        root: &root,
        base,
        filter: &filter,
        pages: s(args, "pages"),
        // Enough to fill the page and to know how many there are roughly.
        enough: offset.saturating_add(take).saturating_add(2_000),
        by_file: mode != "content",
        started: std::time::Instant::now(),
        timed_out: false,
        searched: 0,
        binary: 0,
        large: 0,
        document_error: None,
        in_part: Vec::new(),
        left_out: Vec::new(),
        ignored: None,
        closed,
        held: 0,
        outside: 0,
    };

    // First the matches of every file, then the text around those shown.
    let mut all = scan.run(&ways, if b(args, "include_ignored") { Leave::Nothing } else { Leave::Ignored });
    if all.iter().all(Vec::is_empty) && !scan.timed_out {
        let rest = scan.run_ignored(&ways);
        if rest.iter().any(|h| !h.is_empty()) {
            notes.push("(only files the project's .gitignore excludes match)".to_string());
            all = rest;
        }
    }
    let way = all.iter().position(|h| !h.is_empty()).unwrap_or(0);
    let (matcher, hits) = (&ways[way], std::mem::take(&mut all[way]));
    notes.extend(Some(said[way].clone()).filter(|s| !s.is_empty() && !hits.is_empty()));

    let room = room.min(MAX_RESULT_CHARS);
    let total: usize = hits.iter().map(|h| h.1.len()).sum();
    let mut out;
    let returned;
    let more;
    if mode == "content" {
        let around = default_context(total.saturating_sub(offset).min(take));
        let before = u(args, "context_before").map(|v| v as usize).unwrap_or(around).min(50);
        let after = u(args, "context_after").map(|v| v as usize).unwrap_or(around).min(50);
        let mut skip = offset;
        let mut shown = 0usize;
        let mut chars = 0usize;
        // Matches are shown in order: once one does not fit, no later one is.
        let mut full = false;
        let mut blocks: Vec<String> = Vec::new();
        // Files with matches that did not fit any more.
        let mut rest: Vec<(String, usize)> = Vec::new();
        for (path, found) in &hits {
            let mut todo = found.iter().copied().skip(skip).peekable();
            skip = skip.saturating_sub(found.len());
            let display = rel(&scan.base, path);
            if todo.peek().is_none() {
                continue;
            }
            if full || shown >= take {
                rest.push((display, todo.count()));
                continue;
            }
            // (The pages the match was found in, once more.)
            let Ok(Some((lines, _))) = scan.lines(path, Instant::now() + 2 * SEARCH_TIME) else { continue };
            let is_hit = |i: usize| found.binary_search_by(|(from, to)| if *to < i { std::cmp::Ordering::Less } else if *from > i { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal }).is_ok();
            let mut block: Vec<String> = Vec::new();
            let mut last_shown: Option<usize> = None;
            while let Some(&(from, to)) = todo.peek() {
                if shown >= take || from >= lines.len() {
                    break;
                }
                let hi = (to + after).min(lines.len() - 1);
                let lo = from.saturating_sub(before);
                let joined = last_shown.filter(|ls| lo <= ls + 1);
                let mut rows: Vec<String> = Vec::new();
                if joined.is_none() {
                    let loc = if lines[from].locator.is_empty() { String::new() } else { format!(" [{}]", lines[from].locator) };
                    rows.push(format!("{display}:{}{loc}", lines[from].no));
                }
                rows.extend((joined.map_or(lo, |ls| ls + 1)..=hi).map(|i| fmt_line(&lines[i], &matcher.re, is_hit(i))));
                let size: usize = rows.iter().map(|r| r.chars().count() + 1).sum();
                if chars + size > room && shown > 0 {
                    full = true;
                    break;
                }
                chars += size;
                if joined.is_none() && !block.is_empty() {
                    blocks.push(std::mem::take(&mut block).join("\n"));
                }
                block.extend(rows);
                last_shown = Some(hi.max(last_shown.unwrap_or(0)));
                shown += 1;
                todo.next();
            }
            if !block.is_empty() {
                blocks.push(block.join("\n"));
            }
            let left = todo.count();
            if left > 0 {
                rest.push((display, left));
            }
        }
        // Without context every match is one line: no need for blocks.
        out = blocks.join(if before + after == 0 { "\n" } else { "\n\n" });
        returned = shown;
        more = !rest.is_empty();
        if more {
            let files = rest.len();
            let list: Vec<String> = rest.iter().take(12).map(|(p, n)| format!("{p} ({n})")).collect();
            notes.push(format!("(not shown: {} more match(es) in {}{})", rest.iter().map(|r| r.1).sum::<usize>(), list.join(", "), if files > 12 { format!(" and {} more files", files - 12) } else { String::new() }));
        }
    } else {
        let row = |(p, f): &(PathBuf, Vec<(usize, usize)>)| if mode == "count" { format!("{}:{}", rel(&scan.base, p), f.len()) } else { rel(&scan.base, p) };
        let page = page_of(hits.iter().skip(offset).take(take).map(row), room);
        returned = page.len();
        more = offset + returned < hits.len();
        out = page.join("\n");
        if mode == "count" && !page.is_empty() {
            notes.push(format!("(total matches: {} in {} files)", hits.iter().skip(offset).take(returned).map(|c| c.1.len()).sum::<usize>(), returned));
        }
    }
    if !out.is_empty() {
        notes.extend(base_note);
    } else {
        let place = clean_win_path(&root);
        out = if let Some(why) = Some(&scan).filter(|s| root.is_file() && s.searched == 0).and_then(|s| {
            // The one file that was meant: "no matches" would not be true.
            if s.large > 0 {
                Some("it is larger than 100 MB. Search it with exec (grep -n or rg)")
            } else if s.binary > 0 {
                Some("it is no text file")
            } else if s.held > 0 {
                Some("the owner's rules keep it closed")
            } else {
                s.document_error.as_deref()
            }
        }) {
            let out = format!("{place} was not searched: {why}.");
            (scan.large, scan.binary, scan.held, scan.document_error) = (0, 0, 0, None);
            out
        } else if hits.is_empty() && scan.searched + scan.binary + scan.large + scan.held + scan.outside == 0 && !root.is_file() {
            let asked = PathFilter::told(args);
            format!("No matches found: {} in {place} (0 files searched).", if asked.is_empty() { "there is no file to search".into() } else { format!("no file fits {asked}") })
        } else if hits.is_empty() {
            format!("No matches found for pattern '{pattern}' in {place} ({} files searched).", scan.searched)
        } else {
            format!("No matches from offset {offset} on: there are {}.", if mode == "content" { total } else { hits.len() })
        };
        if hits.is_empty() {
            out.push_str(&not_searched(&scan.left_out, &scan.base));
        }
    }
    if let Some(n) = paginate_note(more, limit, offset, returned) {
        notes.push(n);
    }
    if scan.timed_out {
        notes.push("(stopped after 30 s: the folder is large; narrow path or glob)".into());
    }
    notes.extend(scan.in_part.iter().take(8).cloned());
    if scan.in_part.len() > 8 {
        notes.push(format!("(and {} more documents were searched only in part)", scan.in_part.len() - 8));
    }
    if scan.binary > 0 {
        notes.push(format!("(skipped {} binary/unreadable files)", scan.binary));
    }
    if scan.held > 0 {
        notes.push(crate::rules::closed::left_out(scan.held));
    }
    if scan.outside > 0 {
        notes.push(format!("(not searched: {} link(s) that lead out of the folder this chat may read)", scan.outside));
    }
    if scan.large > 0 {
        notes.push(format!("(skipped {} large files)", scan.large));
    }
    if let Some(e) = &scan.document_error {
        notes.push(format!("(first document error: {e})"));
    }
    if !notes.is_empty() {
        out.push_str("\n\n");
        out.push_str(&notes.join("\n"));
    }
    ok(out)
}

#[cfg(test)]
mod diff_tests {
    use super::unified_diff;

    #[test]
    fn hunks_with_context() {
        let old = "a
b
c
d
e
f
g
h
i
j
";
        let new = "a
b
c
D
e
f
g
h
i
j
k
";
        let d = unified_diff(old, new, 1, 100);
        assert_eq!(d, "@@ -3,3 +3,3 @@
 c
-d
+D
 e
@@ -10,1 +10,2 @@
 j
+k");
        assert_eq!(unified_diff("x", "x", 3, 100), "");
        assert_eq!(unified_diff("", "new
", 3, 100), "@@ -1,0 +1,1 @@
+new");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(dir: &Path) -> WorkspaceScope {
        WorkspaceScope::new(&dir.to_string_lossy(), true)
    }

    fn cx<'a>(sc: &'a WorkspaceScope, reader: &'a str) -> FileCtx<'a> {
        FileCtx { scope: sc, reader, call_id: "c1", max_chars: 32_000 }
    }

    fn find_files(sc: &WorkspaceScope, args: &Value) -> ToolExecutionResult {
        super::find_files(sc, args, MAX_RESULT_CHARS)
    }

    fn grep(sc: &WorkspaceScope, args: &Value) -> ToolExecutionResult {
        super::grep(sc, args, MAX_RESULT_CHARS, None)
    }

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("punibot-files-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn globs() {
        let g = glob_regex("*.py").unwrap();
        assert!(g.is_match("a.py") && g.is_match("x/y/a.py") && !g.is_match("a.pyc"));
        let g = glob_regex("src/**/*.{ts,tsx}").unwrap();
        assert!(g.is_match("src/a.ts") && g.is_match("src/x/y/b.tsx") && !g.is_match("lib/a.ts"));
    }

    #[test]
    fn edit_file_modes() {
        let d = tmp();
        let sc = scope(&d);
        let p = d.join("f.txt");
        fs::write(&p, "a=1\r\nb=1\r\nc=1\r\n").unwrap();
        // Ambiguous match is refused.
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "f.txt", "old_text": "=1", "new_text": "=2"}));
        assert!(r.is_error && r.output.contains("3 times"), "{}", r.output);
        // occurrence picks one.
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "f.txt", "old_text": "=1", "new_text": "=2", "occurrence": 2}));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), "a=1\r\nb=2\r\nc=1\r\n");
        // expected_replacements guard.
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "f.txt", "old_text": "=1", "new_text": "=3", "replace_all": true, "expected_replacements": 3}));
        assert!(r.is_error);
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "f.txt", "old_text": "=1", "new_text": "=3", "replace_all": true, "expected_replacements": 2}));
        assert!(!r.is_error, "{}", r.output);
        // LF old_text matches a CRLF file and keeps CRLF.
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "f.txt", "old_text": "a=3\nb=2", "new_text": "a=0\nb=0"}));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), "a=0\r\nb=0\r\nc=3\r\n");
        // Trailing-whitespace tolerant fallback.
        fs::write(&p, "x = 1   \ny = 2\n").unwrap();
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "f.txt", "old_text": "x = 1\ny = 2", "new_text": "x = 5\ny = 6"}));
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), "x = 5\ny = 6\n");
        // Outside the workspace is refused.
        let r = edit_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "../evil.txt", "old_text": "", "new_text": "x"}));
        assert!(r.is_error);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn read_find_grep() {
        let d = tmp();
        let sc = scope(&d);
        fs::create_dir_all(d.join("src/deep")).unwrap();
        fs::create_dir_all(d.join("node_modules/x")).unwrap();
        fs::write(d.join("src/deep/main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
        fs::write(d.join("src/lib.py"), "def hello():\n    pass\n").unwrap();
        fs::write(d.join("node_modules/x/hello.js"), "hello").unwrap();
        fs::write(d.join("img.png"), b"\x89PNG\r\n\x1a\n0000").unwrap();

        let r = read_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "src/deep/main.rs", "offset": 2, "limit": 1}));
        assert_eq!(r.output, "2|     println!(\"hello\");\n\n(Showing lines 2-2 of 3. Use offset=3 to continue.)");
        let r = read_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "src/deep/main.rs", "offset": 2, "limit": 1}));
        assert!(r.output.starts_with("[File unchanged"), "{}", r.output);
        let r = read_file(&cx(&sc, &d.to_string_lossy()), &json!({"path": "img.png"}));
        assert_eq!(r.images.len(), 1);
        assert!(r.images[0].starts_with("data:image/png;base64,"));

        let r = find_files(&sc, &json!({"glob": "*.rs"}));
        assert_eq!(r.output, "src/deep/main.rs");
        let r = find_files(&sc, &json!({"query": "hello"}));
        assert!(r.output.starts_with("No files found for query 'hello' in ") && r.output.contains("Not searched: node_modules/."), "{}", r.output);
        let r = find_files(&sc, &json!({"type": "py"}));
        assert_eq!(r.output, "src/lib.py");

        let r = grep(&sc, &json!({"pattern": "hel+o", "context_before": 0, "context_after": 0}));
        assert!(r.output.contains("src/deep/main.rs:2\n> 2|     println!(\"hello\");"), "{}", r.output);
        assert!(r.output.contains("src/lib.py:1"));
        assert!(!r.output.contains("node_modules"));
        let r = grep(&sc, &json!({"pattern": "HELLO", "case_insensitive": true, "output_mode": "count"}));
        assert!(r.output.contains("(total matches: 2 in 2 files)"), "{}", r.output);
        let r = grep(&sc, &json!({"pattern": "hello", "output_mode": "files_with_matches", "head_limit": 1}));
        assert!(r.output.contains("use offset=1 to continue"), "{}", r.output);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn whole_files_are_not_overwritten_unseen() {
        let d = tmp();
        let sc = scope(&d);
        let c = cx(&sc, "reader-a");
        let p = d.join("notes.md");
        fs::write(&p, "one\r\ntwo\r\n").unwrap();
        let write = |c: &FileCtx, text: &str| write_file(c, &json!({ "path": "notes.md", "content": text }));
        // A short text (a generator's template) may go, and the answer says what it was.
        let r = write(&cx(&sc, "reader-b"), "one\n");
        assert!(!r.is_error && r.output.contains("replaced a file of 2 lines; you have not read it") && r.output.ends_with("These lines are gone:\n2| two"), "{}", r.output);
        fs::write(&p, "one\r\ntwo\r\n").unwrap();
        assert!(!read_file(&c, &json!({ "path": "notes.md" })).is_error);
        let r = write(&c, "one\n2\n");
        assert!(!r.output.contains("replaced a file"), "{}", r.output);
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), "one\r\n2\r\n", "the file keeps its line breaks");
        assert_eq!(r.file_edits.len(), 1);
        // Its own write is known; a change from outside is not.
        assert!(!write(&c, "one\n3\n").is_error);
        let theirs: String = (0..40).map(|i| format!("the user's text {i}\n")).collect();
        fs::write(&p, &theirs).unwrap();
        let r = write(&c, "x");
        assert!(r.is_error && r.output.contains("changed on disk"), "{}", r.output);
        fs::write(&p, "the user's text\n").unwrap();
        // A small edit of a file changed meanwhile keeps that change.
        let r = edit_file(&c, &json!({ "path": "notes.md", "old_text": "user's", "new_text": "reader's" }));
        assert!(!r.is_error && r.output.contains("those changes are kept"), "{}", r.output);
        // New files, empty ones and placeholders.
        assert!(write_file(&c, &json!({ "path": "a/b.json", "content": { "x": 1 } })).output.starts_with("Created"));
        assert_eq!(fs::read_to_string(d.join("a/b.json")).unwrap(), "{\n  \"x\": 1\n}\n");
        let r = write_file(&c, &json!({ "path": "c.py", "content": "def a():\n    pass\n# ... rest of the code ...\n" }));
        assert!(r.is_error && !d.join("c.py").exists(), "{}", r.output);
        let r = write_file(&c, &json!({ "path": "s.ps1", "content": "Write-Host 'Chào'" }));
        assert!(!r.is_error && fs::read(d.join("s.ps1")).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]), "PowerShell 5.1 needs the mark");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_refused_text_is_kept_and_needs_only_a_word() {
        let d = tmp();
        let sc = scope(&d);
        let p = d.join("long.txt");
        let old: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let full = |r: &str, args: Value| write_file(&cx(&sc, r), &args);
        let text = json!({ "path": "long.txt", "content": "new\n" });
        let go = json!({ "path": "long.txt", "confirm": true });
        fs::write(&p, &old).unwrap();
        let r = full("k1", text.clone());
        assert!(r.is_error && r.output.contains("(100 lines) and you have not read it") && r.output.contains("100 lines you have not seen would be gone:\n1| line 1\n"), "{}", r.output);
        assert!(r.output.contains("30| line 30\n… and 70 more") && r.output.contains(r#"{"confirm":true,"path":"long.txt"}"#), "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), old);
        // Another conversation has nothing to confirm.
        assert!(full("k2", go.clone()).output.contains("no text is kept"));
        let r = full("k1", go.clone());
        assert!(!r.is_error && r.file_edits.len() == 1, "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), "new\n");
        assert!(full("k1", go.clone()).is_error, "it is written once");
        // Changed since the question: asked again, about what is there now.
        fs::write(&p, &old).unwrap();
        assert!(full("k3", text.clone()).is_error);
        fs::write(&p, old.replace("line", "row")).unwrap();
        let r = full("k3", go.clone());
        assert!(r.is_error && r.output.contains("1| row 1"), "{}", r.output);
        assert!(!full("k3", go.clone()).is_error);
        // Sent again as a whole: that is an answer, too.
        fs::write(&p, &old).unwrap();
        assert!(full("k4", text.clone()).is_error && !full("k4", text.clone()).is_error);
        // One line can be a whole file.
        fs::write(d.join("data.json"), "x".repeat(50_000)).unwrap();
        assert!(full("k4", json!({ "path": "data.json", "content": "{}" })).is_error);
        // What is no text cannot be shown.
        fs::write(d.join("a.bin"), [0u8, 1, 2]).unwrap();
        let r = full("k4", json!({ "path": "a.bin", "content": "x" }));
        assert!(r.is_error && r.output.contains("not a text file"), "{}", r.output);
        assert!(!full("k4", json!({ "path": "a.bin", "confirm": true })).is_error);
        let _ = fs::remove_dir_all(&d);
    }

    /// A list open in a spreadsheet, a log its program writes: what cannot be
    /// read or written now is there all the same.
    #[cfg(windows)]
    #[test]
    fn a_file_somebody_holds_is_neither_new_nor_gone() {
        let d = tmp();
        let sc = scope(&d);
        let c = cx(&sc, "held");
        let p = d.join("so.txt");
        let old: String = (1..=200).map(|i| format!("khách {i}\n")).collect();
        fs::write(&p, &old).unwrap();
        let write = |text: &str| write_file(&c, &json!({ "path": "so.txt", "content": text }));
        let edit = |old: &str| edit_file(&c, &json!({ "path": "so.txt", "old_text": old, "new_text": "x" }));
        let go = || write_file(&c, &json!({ "path": "so.txt", "confirm": true }));
        // Nobody else may read it.
        let held = fs::File::open(&p).unwrap();
        held.lock().unwrap();
        let r = write("mới\n");
        assert!(r.is_error && r.output.contains("what it holds now cannot be read: another program has the file open") && r.output.contains("Nothing was written"), "{}", r.output);
        assert!(edit("khách 7\n").is_error);
        drop(held);
        assert_eq!(fs::read_to_string(&p).unwrap(), old);
        // Free again, the kept text has to ask like any other.
        let r = go();
        assert!(r.is_error && r.output.contains("200 lines you have not seen"), "{}", r.output);
        assert!(!go().is_error);
        assert_eq!(fs::read_to_string(&p).unwrap(), "mới\n");
        // Everybody may read it, nobody may write.
        let held = fs::File::open(&p).unwrap();
        held.lock_shared().unwrap();
        let r = write("một dòng dài hơn\n");
        assert!(r.is_error && r.output.contains("failed to write so.txt: another program has the file open"), "{}", r.output);
        assert!(edit("mới").is_error);
        drop(held);
        assert_eq!(fs::read_to_string(&p).unwrap(), "mới\n");
        assert!(!go().is_error);
        assert_eq!(fs::read_to_string(&p).unwrap(), "một dòng dài hơn\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_part_that_was_read_is_not_the_whole_file() {
        let d = tmp();
        let sc = scope(&d);
        let c = cx(&sc, "part");
        let old: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        fs::write(d.join("a.txt"), &old).unwrap();
        read_file(&c, &json!({ "path": "a.txt", "limit": 40 }));
        let write = |text: &str| write_file(&c, &json!({ "path": "a.txt", "content": text }));
        let r = write("x\n");
        assert!(r.is_error && r.output.contains("only a part of it") && r.output.contains("60 lines you have not seen") && r.output.contains("41| line 41"), "{}", r.output);
        // Only lines it knows change: nothing to ask.
        let r = write(&old.replace("line 7\n", "seven\n"));
        assert!(!r.is_error && !r.output.contains("gone"), "{}", r.output);
        fs::write(d.join("b.txt"), &old).unwrap();
        read_file(&c, &json!({ "path": "b.txt", "offset": 1, "limit": 60 }));
        read_file(&c, &json!({ "path": "b.txt", "offset": 61 }));
        assert!(!write_file(&c, &json!({ "path": "b.txt", "content": "x" })).is_error, "both halves are the whole");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_edit_shows_what_it_wrote_when_that_was_not_sent() {
        let d = tmp();
        let sc = scope(&d);
        let c = cx(&sc, "shows");
        fs::write(d.join("a.py"), "class A:\n    def f(self):\n        one()\n        two()\n\nx = 1\n").unwrap();
        let edit = |old: &str, new: &str, more: Value| {
            let mut args = json!({ "path": "a.py", "old_text": old, "new_text": new });
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            edit_file(&c, &args)
        };
        let r = edit("def f(self):\n    one()\n    two()", "def f(self):\n    one()\n    1.5\n    two()", json!({}));
        assert!(r.output.contains("different indentation") && r.output.contains("The file now reads:\n1| class A:\n2|     def f(self):\n3|         one()\n4|         1.5\n"), "{}", r.output);
        assert!(r.output.contains("the lines from 4 on moved by +1"), "{}", r.output);
        // To the letter: only what moved.
        let r = edit("x = 1", "x = 2", json!({ "occurrence": 0, "line_hint": 3 }));
        assert!(!r.is_error && r.output.ends_with("(1 replacement at line 7)"), "{}", r.output);
        let r = edit("one()\n", "one()\n        more()\n", json!({ "occurrence": 1, "line_hint": 40, "replace_all": false }));
        assert!(r.output.ends_with("(1 replacement at line 3; the lines from 4 on moved by +1)"), "{}", r.output);
        // Somebody else was at it: the place as it is now.
        fs::write(d.join("a.py"), "y = 0\nx = 2\n").unwrap();
        let r = edit("x = 2", "x = 3", json!({}));
        assert!(r.output.contains("those changes are kept") && r.output.ends_with("The file now reads:\n1| y = 0\n2| x = 3"), "{}", r.output);
        let _ = fs::remove_dir_all(&d);
    }

    /// What a shell calls /tmp/x is the same file for the file tools.
    #[cfg(windows)]
    #[test]
    fn scratch_files_lie_where_git_bash_looks() {
        let d = tmp();
        let sc = scope(&d);
        let c = cx(&sc, "scratch");
        let name = format!("punibot-scratch-{}.py", uuid::Uuid::new_v4().simple());
        let path = format!("/tmp/{name}");
        let r = write_file(&c, &json!({ "path": path, "content": "print(1)\n" }));
        let there = std::env::temp_dir().join(&name);
        assert!(!r.is_error && there.exists(), "{}", r.output);
        assert!(!edit_file(&c, &json!({ "path": path, "old_text": "1", "new_text": "2" })).is_error);
        assert!(read_file(&c, &json!({ "path": path })).output.starts_with("1| print(2)"));
        let r = write_file(&c, &json!({ "path": "/c/Windows/punibot-scratch.txt", "content": "x" }));
        assert!(r.is_error && r.output.contains("only use files below"), "{}", r.output);
        let _ = fs::remove_file(there);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_page_is_shown_again_when_asked_twice() {
        let d = tmp();
        let sc = scope(&d);
        let c = cx(&sc, "again");
        fs::write(d.join("a.txt"), "1\n2\n").unwrap();
        let read = || read_file(&c, &json!({ "path": "a.txt" })).output;
        assert!(read().starts_with("1| 1"));
        assert!(read().starts_with("[File unchanged"));
        assert!(read().starts_with("1| 1"));
        assert!(read_file(&c, &json!({ "path": "a.txt", "force": true })).output.starts_with("1| 1"));
        assert_eq!((page_chars(32_000), page_chars(8_000), page_chars(64_000)), (50_000, 8_000, 64_000));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn globs_are_read_the_way_they_are_meant() {
        assert_eq!(glob_list("*.ts, *.tsx|a.{js,jsx}"), ["*.ts", "*.tsx", "a.{js,jsx}"]);
        assert_eq!(glob_list("*.ts !*.test.ts"), ["*.ts", "!*.test.ts"]);
        assert_eq!(glob_list("My Docs/*.md"), ["My Docs/*.md"]);
        let d = tmp();
        let sc = scope(&d);
        for f in ["src/main.rs", "src/web/app.ts", "src/web/app.test.ts", "lib/x.rs", "build/tool.js", "notes.md"] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), "needle\n").unwrap();
        }
        let found = |args: Value| find_files(&sc, &args).output;
        let full = d.to_string_lossy().replace('\\', "/");
        assert_eq!(found(json!({ "glob": format!("{full}/src/**/*.rs") })), "src/main.rs");
        assert_eq!(found(json!({ "glob": d.join("lib").join("*.rs").to_string_lossy() })), "lib/x.rs");
        assert_eq!(found(json!({ "path": "src", "glob": "src/**/*.ts,!*.test.ts" })), "src/web/app.ts");
        assert_eq!(found(json!({ "path": "src/web", "glob": "web/*.test.ts" })), "src/web/app.test.ts");
        assert_eq!(found(json!({ "path": "src/web", "glob": "../../lib/*.rs" })), "lib/x.rs");
        assert_eq!(found(json!({ "path": "src/**/*.rs" })), "src/main.rs");
        assert_eq!(found(json!({ "glob": "*.rs *.md" })), "lib/x.rs\nnotes.md\nsrc/main.rs");
        assert_eq!(found(json!({ "type": "rs,md" })), "lib/x.rs\nnotes.md\nsrc/main.rs");
        // A folder left out by its name is searched when the glob names it.
        assert_eq!(found(json!({ "glob": "build/*.js" })), "build/tool.js");
        let none = found(json!({ "glob": "*.js" }));
        assert!(none.starts_with("No files found for glob '*.js' in ") && none.contains("Not searched: build/.") && none.contains("include_ignored"), "{none}");
        assert_eq!(found(json!({ "glob": "*.js", "include_ignored": true })), "build/tool.js");
        // Paths of the project can be used as they are; those of another folder say from where they count.
        let open = WorkspaceScope::new(&d.join("src").to_string_lossy(), false);
        let out = grep(&open, &json!({ "pattern": "needle", "path": "../lib" })).output;
        assert!(out.starts_with("x.rs:1\n") && out.contains("(paths are relative to ") && out.ends_with("lib)"), "{out}");
        // Outside of what this chat may see it stays closed.
        let r = find_files(&sc, &json!({ "glob": "../../**/*.rs" }));
        assert!(r.is_error && r.output.contains("outside the workspace"), "{}", r.output);
        let hits = |args: Value| grep(&sc, &args).output;
        assert_eq!(hits(json!({ "pattern": "needle", "path": "src", "glob": "src/**/*.rs", "output_mode": "files_with_matches" })), "src/main.rs");
        assert_eq!(hits(json!({ "pattern": "needle", "glob": "*.rs,*.md", "output_mode": "files_with_matches" })), "lib/x.rs\nnotes.md\nsrc/main.rs");
        let none = hits(json!({ "pattern": "needle", "glob": "*.zig" }));
        assert!(none.contains("no file fits glob '*.zig'") && none.contains("(0 files searched)"), "{none}");
        let none = hits(json!({ "pattern": "absent" }));
        assert!(none.starts_with("No matches found for pattern 'absent' in ") && none.contains("(5 files searched)") && none.contains("Not searched: build/"), "{none}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_repository_says_itself_what_a_build_made() {
        let d = tmp();
        let sc = scope(&d);
        for f in [".git/HEAD", "build/webpack.config.js", "node_modules/x/build.js", "web/dist/out.js", "target/CACHEDIR.TAG", "target/x.d", "venv/pyvenv.cfg"] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), "needle\n").unwrap();
        }
        let hits = |args: Value| grep(&sc, &args).output;
        let names = json!({ "pattern": "needle", "output_mode": "files_with_matches" });
        assert_eq!(hits(names.clone()), "build/webpack.config.js\nweb/dist/out.js");
        assert_eq!(hits(json!({ "pattern": "needle", "output_mode": "files_with_matches", "glob": "*.js !node_modules/**" })), "build/webpack.config.js\nweb/dist/out.js");
        fs::write(d.join(".gitignore"), "dist/\n").unwrap();
        let none = hits(json!({ "pattern": "absent" }));
        assert!(none.contains("web/dist/") && none.contains("node_modules/") && none.contains("target/") && none.contains("venv/"), "every folder left out is named: {none}");
        assert_eq!(hits(names), "build/webpack.config.js");
        assert_eq!(hits(json!({ "pattern": "needle", "output_mode": "files_with_matches", "include_ignored": true })), "build/webpack.config.js\nnode_modules/x/build.js\ntarget/CACHEDIR.TAG\ntarget/x.d\nvenv/pyvenv.cfg\nweb/dist/out.js");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn patterns_of_other_greps_and_over_several_lines() {
        let d = tmp();
        let sc = scope(&d);
        fs::write(d.join("a.rs"), "// TODO x\nfn main() {\n    run();\n}\nlet bar = a|b;\n").unwrap();
        let hits = |p: &str| grep(&sc, &json!({ "pattern": p, "context_before": 0, "context_after": 0 })).output;
        let r = hits(r"TODO\|FIXME");
        assert!(r.contains("> 1| // TODO x") && r.contains("was read as TODO|FIXME"), "{r}");
        assert!(hits(r"\(TODO\|FIXME\) x").contains("> 1| // TODO x"));
        let r = hits(r"a\|b");
        assert!(r.contains("> 5| let bar") && !r.contains("was read as"), "a plain bar that is there: {r}");
        let r = hits(r"main\(\) \{\n\s+run");
        assert!(r.starts_with("a.rs:2\n> 2| fn main() {\n> 3|     run();"), "{r}");
        assert!(hits("main() {\n    run").contains("a.rs:2"), "copied code with its line break");
        let r = grep(&sc, &json!({ "pattern": "{\n    run", "fixed_strings": true })).output;
        assert!(r.starts_with("a.rs:2\n"), "{r}");
        assert!(hits(r"TODO x\n\n").starts_with("No matches found"));
        let _ = fs::remove_dir_all(&d);
    }

    /// Following the offsets of the notes shows everything, once.
    #[test]
    fn pages_lose_nothing() {
        let d = tmp();
        let sc = scope(&d);
        for i in 0..250 {
            fs::write(d.join(format!("{i:03}-{}.txt", "n".repeat(110))), "").unwrap();
        }
        let next = |out: &str| out.split("; use offset=").nth(1).map(|t| t.split(' ').next().unwrap().parse::<usize>().unwrap());
        let (mut seen, mut offset, mut pages) = (Vec::new(), 0, 0);
        loop {
            let out = super::find_files(&sc, &json!({ "offset": offset }), 9_000).output;
            assert!(out.chars().count() < 9_200, "{}", out.len());
            seen.extend(out.lines().filter(|l| l.ends_with(".txt")).map(|l| l[..3].parse::<usize>().unwrap()));
            pages += 1;
            let Some(n) = next(&out) else { break };
            offset = n;
        }
        assert!(pages > 3 && seen == (0..250).collect::<Vec<_>>(), "{pages} pages, {} paths", seen.len());
        fs::write(d.join("many.log"), (0..900).map(|i| format!("item {i} {}\n", "é".repeat(60 + i % 50))).collect::<String>()).unwrap();
        for more in [json!({}), json!({ "context_before": 1, "context_after": 1 })] {
            let (mut seen, mut offset) = (Vec::new(), 0);
            loop {
                let mut args = json!({ "pattern": "^item", "offset": offset, "head_limit": 0 });
                args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
                let out = grep(&sc, &args).output;
                assert!(out.chars().count() < MAX_RESULT_CHARS + 500);
                // (With context the page begins with the line before its first match, which was shown already.)
                let last = seen.last().copied().filter(|_| more.get("context_before").is_some()).unwrap_or(0);
                let page: Vec<usize> = out.lines().filter(|l| l.starts_with("many.log:") || l.starts_with("> ")).filter_map(|l| l.strip_prefix("> ")?.split('|').next()?.parse().ok()).filter(|l| *l > last).collect();
                let Some(n) = next(&out) else {
                    seen.extend(page);
                    break;
                };
                seen.extend(page.into_iter().take(n - offset));
                offset = n;
            }
            assert_eq!(seen, (1..=900).collect::<Vec<_>>());
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// Names and text from a Mac, where an accent is a character of its own.
    #[test]
    fn accents_in_two_pieces_are_found_by_the_usual_ones() {
        use unicode_normalization::UnicodeNormalization;
        let apart = |t: &str| t.nfd().collect::<String>();
        let d = tmp();
        let (sc, reader) = (scope(&d), uuid::Uuid::new_v4().to_string());
        let cx = cx(&sc, &reader);
        fs::create_dir_all(d.join("vn")).unwrap();
        let mac = d.join("vn").join(apart("tài liệu.txt"));
        fs::write(&mac, apart("tiếng Việt ổn\ndòng hai\n")).unwrap();
        fs::write(d.join("vn/khác.txt"), "tiếng Việt khác\n").unwrap();
        let r = read_file(&cx, &json!({ "path": "vn/tài liệu.txt" }));
        assert!(!r.is_error && composed(&r.output).contains("tiếng Việt ổn"), "{}", r.output);
        for args in [json!({ "query": "tài liệu" }), json!({ "glob": "**/tài*.txt" }), json!({ "query": apart("TÀI") })] {
            assert!(composed(&find_files(&sc, &args).output).contains("vn/tài liệu.txt"), "{args}");
        }
        for args in [json!({ "pattern": "tiếng việt", "case_insensitive": true }), json!({ "pattern": apart("tiếng Việt") }), json!({ "pattern": "Vi[ệé]t (ổn|khác)" })] {
            let r = grep(&sc, &args);
            assert!(composed(&r.output).contains("vn/tài liệu.txt:1") && r.output.contains("vn/khác.txt:1"), "{args}: {}", r.output);
        }
        let r = edit_file(&cx, &json!({ "path": "vn/tài liệu.txt", "old_text": "dòng hai", "new_text": "dòng thứ hai" }));
        assert!(!r.is_error && r.output.contains("accents"), "{}", r.output);
        assert_eq!(fs::read_to_string(&mac).unwrap(), apart("tiếng Việt ổn\ndòng ") + "thứ " + &apart("hai\n"), "the rest stays as it was");
        // Written over, not beside it.
        let r = write_file(&cx, &json!({ "path": "vn/tài liệu.txt", "content": "mới\n" }));
        assert!(!r.is_error && fs::read_dir(d.join("vn")).unwrap().count() == 2 && fs::read_to_string(&mac).unwrap() == "mới\n", "{}", r.output);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_edit_that_deletes_lines_leaves_none_behind() {
        let d = tmp();
        let (sc, reader) = (scope(&d), uuid::Uuid::new_v4().to_string());
        let cx = cx(&sc, &reader);
        fs::write(d.join("a.md"), "| A |\r\n| B |\r\n| C |\r\n").unwrap();
        let r = edit_file(&cx, &json!({ "path": "a.md", "old_text": "| B |", "new_text": "" }));
        assert!(!r.is_error && fs::read_to_string(d.join("a.md")).unwrap() == "| A |\r\n| C |\r\n", "{}", r.output);
        assert!(r.output.contains("1 replacement at line 2; the lines from 3 on moved by -1"), "{}", r.output);
        let r = edit_file(&cx, &json!({ "path": "a.md", "old_text": " C", "new_text": "" }));
        assert!(!r.is_error && fs::read_to_string(d.join("a.md")).unwrap() == "| A |\r\n| |\r\n", "{}", r.output);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn long_files_are_paged_and_wrong_names_get_hints() {
        let d = tmp();
        let sc = scope(&d);
        let c = FileCtx { scope: &sc, reader: "pages", call_id: "c", max_chars: 4_000 };
        let body: String = (1..=500).map(|i| format!("line number {i} with some words\n")).collect();
        fs::write(d.join("long.txt"), &body).unwrap();
        let r = read_file(&c, &json!({ "path": "long.txt" }));
        assert!(r.output.chars().count() <= 4_000, "{}", r.output.len());
        let next: usize = r.output.split("offset=").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
        assert!(r.output.contains("of 500. Use offset="), "{}", r.output);
        assert!(read_file(&c, &json!({ "path": "long.txt", "offset": next })).output.starts_with(&format!("{next}| line number {next} ")));
        fs::write(d.join("min.js"), format!("x{}", "y".repeat(9_000))).unwrap();
        assert!(read_file(&c, &json!({ "path": "min.js" })).output.contains("more characters in this line"));
        fs::create_dir_all(d.join("src/app")).unwrap();
        fs::write(d.join("src/app/main_window.rs"), "x").unwrap();
        assert!(read_file(&c, &json!({ "path": "main_window.rs" })).output.contains("Did you mean src/app/main_window.rs?"));
        assert!(read_file(&c, &json!({ "path": "src/app/main_windw.rs" })).output.contains("Did you mean src/app/main_window.rs?"));
        assert!(read_file(&c, &json!({ "path": "src" })).output.contains("is a folder"));
        let _ = fs::remove_dir_all(&d);
    }

    /// Code that is searched for as it stands, folders that are called like a
    /// pattern, and patterns where a name belongs.
    #[test]
    fn what_was_meant_is_found() {
        let dir = tmp();
        let sc = scope(&dir);
        for (f, t) in [
            ("src/a.rs", "fn total(a: u8) -> u8 {\n    a\n}\nstruct Foo {\n    // two\n    field: u8,\n}\n"),
            ("src/b.js", "const x = items[0];\nconst p = `$price`;\n// C:\\temp\\new\n"),
            ("app/[id]/page.tsx", "export default 1\n"),
            ("app/[...slug]/page.tsx", "export default 2\n"),
            ("app/[[...all]]/page.tsx", "export default 3\n"),
            ("app/i/page.tsx", "export default 4\n"),
        ] {
            let p = dir.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, t).unwrap();
        }
        let text = |args: Value| grep(&sc, &args).output;
        for (p, line) in [("fn total(a: u8)", "> 1| fn total"), ("items[0]", "> 1| const x"), ("$price", "> 2| const p"), (r"C:\temp\new", "> 3| // C:")] {
            let out = text(json!({ "pattern": p }));
            assert!(out.contains(line) && out.contains("it was found as plain text"), "{p}: {out}");
        }
        // A regex that finds something is one.
        let out = text(json!({ "pattern": r"total\(a: \w+\)" }));
        assert!(out.contains("> 1| fn total") && !out.contains("plain text"), "{out}");
        assert!(text(json!({ "pattern": "nothing(at all)" })).starts_with("No matches found for pattern"));
        // Over several lines.
        for args in [json!({ "pattern": r"struct Foo \{[\s\S]*?field" }), json!({ "pattern": "struct Foo .*?field", "multiline": true })] {
            let out = text(args.clone());
            assert!(out.contains("> 4| struct Foo {") && out.contains("> 6|     field: u8"), "{args}: {out}");
        }
        assert!(text(json!({ "pattern": "struct Foo .*?field" })).starts_with("No matches"));
        // Names with brackets.
        let names = |args: Value| find_files(&sc, &args).output;
        assert_eq!(names(json!({ "glob": "app/[id]/page.tsx" })), "app/[id]/page.tsx\napp/i/page.tsx");
        assert_eq!(names(json!({ "glob": "**/[...slug]/page.tsx" })), "app/[...slug]/page.tsx");
        assert_eq!(names(json!({ "glob": "app/[[...all]]/*" })), "app/[[...all]]/page.tsx");
        assert!(text(json!({ "pattern": "export default", "glob": "app/[id]/*.tsx" })).contains("app/[id]/page.tsx:1"));
        assert!(glob_regex("a[!b]c").unwrap().is_match("axc") && !glob_regex("a[!b]c").unwrap().is_match("abc") && glob_regex("a[b-d]c").unwrap().is_match("acc") && glob_regex("[]").is_some());
        // A pattern where a name belongs.
        assert_eq!(names(json!({ "query": "*.rs" })), "src/a.rs");
        assert_eq!(names(json!({ "query": "page.* slug" })), "app/[...slug]/page.tsx");
        let _ = fs::remove_dir_all(dir);
    }

    /// The one file somebody asks about: "no matches" has to be true.
    #[test]
    fn a_file_that_was_not_searched_is_said_to_be() {
        let dir = tmp();
        let sc = scope(&dir);
        fs::write(dir.join("a.bin"), b"\0\x01\x02needle\0").unwrap();
        let big = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n".repeat(340_000) + "the needle\n";
        fs::write(dir.join("big.log"), big).unwrap();
        let ask = |path: &str| grep(&sc, &json!({ "pattern": "needle", "path": path })).output;
        assert!(ask("a.bin").contains("a.bin was not searched: it is no text file"), "{}", ask("a.bin"));
        assert!(ask("big.log").contains("> 340001| the needle"), "{}", ask("big.log"));
        // In a folder it is passed over, and that is said.
        let all = ask(".");
        assert!(all.contains("No matches found") && all.contains("(skipped 1 large files)"), "{all}");
        let closed = Closed::of(&crate::rules::parse("## A\nCấm đọc: big.log", "RULES.md")).unwrap();
        let out = super::grep(&sc, &json!({ "pattern": "needle", "path": "big.log" }), 9_000, Some(&closed)).output;
        assert!(out.contains("was not searched: the owner's rules keep it closed"), "{out}");
        let _ = fs::remove_dir_all(dir);
    }

    /// A link in the folder to a file elsewhere: `read_file` refuses it, so `grep`
    /// does not show what is in it either.
    #[cfg(windows)]
    #[test]
    fn a_link_out_of_the_folder_is_not_searched() {
        use std::os::windows::fs::symlink_file;
        let top = tmp();
        let (ws, away) = (top.join("ws"), top.join("away"));
        let docs = ws.join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::create_dir_all(&away).unwrap();
        fs::write(away.join("private.txt"), "needle theirs\n").unwrap();
        fs::write(ws.join("own.txt"), "needle mine\n").unwrap();
        let (sc, open) = (scope(&ws), WorkspaceScope::new(&ws.to_string_lossy(), false));
        let ask = |sc: &WorkspaceScope, path: &str| grep(sc, &json!({ "pattern": "needle", "path": path })).output;
        assert!(ask(&sc, ".").contains("needle mine") && !ask(&sc, ".").contains("link"), "{}", ask(&sc, "."));
        // Links to folders are never gone into; anybody may make one.
        let mut made = std::process::Command::new("cmd");
        assert!(crate::proc::hide_std(&mut made).args(["/c", "mklink", "/J"]).arg(docs.join("folder")).arg(&away).output().unwrap().status.success());
        let out = ask(&sc, "docs");
        assert!(out.starts_with("No matches found for pattern") && out.contains("(not searched: 1 link(s) that lead out"), "{out}");
        assert!(!ask(&open, "docs").contains("not searched"));
        // Links to files: only with Windows' developer mode, or as an administrator.
        if symlink_file(away.join("private.txt"), docs.join("notes.txt")).is_ok() {
            symlink_file(ws.join("own.txt"), docs.join("mine.txt")).unwrap();
            assert!(read_file(&cx(&sc, "links"), &json!({ "path": "docs/notes.txt" })).is_error);
            for args in [json!({ "pattern": "needle", "path": "docs" }), json!({ "pattern": "needle", "glob": "docs/*.txt" }), json!({ "pattern": "needle", "include_ignored": true })] {
                let out = grep(&sc, &args).output;
                assert!(out.contains("docs/mine.txt") && !out.contains("theirs") && out.contains("(not searched: "), "{args}: {out}");
            }
            // It is still there by its name, and a chat without limits reads it.
            assert!(find_files(&sc, &json!({ "query": "notes" })).output.contains("docs/notes.txt"));
            assert!(ask(&open, "docs").contains("needle theirs"));
        }
        let _ = fs::remove_dir_all(top);
    }

    /// A line that looks like a placeholder may be meant: one word is enough.
    #[test]
    fn a_line_like_a_placeholder_can_be_insisted_on() {
        let d = tmp();
        let sc = scope(&d);
        let reader = uuid::Uuid::new_v4().to_string();
        let c = cx(&sc, &reader);
        let old: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let text = "# ghi chú\n# Phần còn lại giữ nguyên...\n";
        fs::write(d.join("long.txt"), &old).unwrap();
        for (f, questions) in [("new.txt", 1), ("long.txt", 2)] {
            let mut r = write_file(&c, &json!({ "path": f, "content": text }));
            assert!(r.is_error && r.output.contains("placeholder line `# Phần còn lại giữ nguyên...`") && r.output.contains("\"confirm\":true"), "{}", r.output);
            for _ in 1..questions {
                // That lines nobody has seen would go is a question of its own.
                r = write_file(&c, &json!({ "path": f, "confirm": true }));
                assert!(r.is_error && r.output.contains("100 lines you have not seen"), "{}", r.output);
            }
            assert!(!write_file(&c, &json!({ "path": f, "confirm": true })).is_error);
            assert_eq!(fs::read_to_string(d.join(f)).unwrap(), text);
        }
        // Prices and rules of a shop are no placeholders.
        let r = write_file(&c, &json!({ "path": "shop.md", "content": "- Không đổi trả hàng giảm giá, hàng khuyến mãi...\n* Giữ nguyên giá cho khách quen…\n" }));
        assert!(!r.is_error, "{}", r.output);
        let _ = fs::remove_dir_all(&d);
    }

    /// `BM` begins a picture, and the number of many a form.
    #[test]
    fn a_text_that_begins_like_a_picture_is_a_text() {
        let dir = tmp();
        let sc = scope(&dir);
        let c = cx(&sc, "bm");
        let text = "BM01/QT-05: Phiếu đề nghị thanh toán;Số tiền\nBM02;150000\n";
        fs::write(dir.join("bm.csv"), text).unwrap();
        let mut picture = b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\x18\0".to_vec();
        picture.resize(58, 0);
        fs::write(dir.join("it's.bmp"), &picture).unwrap();
        assert_eq!((detect_image_mime(text.as_bytes()), detect_image_mime(&picture), detect_image_mime(b"BM")), (None, Some("image/bmp"), None));
        let r = read_file(&c, &json!({ "path": "bm.csv" }));
        assert!(r.images.is_empty() && r.output.starts_with("1| BM01/QT-05: Phiếu đề nghị"), "{}", r.output);
        assert!(grep(&sc, &json!({ "pattern": "150000" })).output.contains("bm.csv:2"));
        // Nor are others models do not take: their first bytes tell.
        for (name, head, what, how) in [
            ("a.jpg", b"\0\0\0\x20ftypavif\0\0\0\0avifmif1".as_slice(), "an AVIF picture", "python with Pillow"),
            ("a.heic", b"\0\0\0\x18ftypheic\0\0\0\0mif1".as_slice(), "a HEIC picture", "python with Pillow"),
            ("a.tif", b"II*\0\x08\0\0\0".as_slice(), "a TIFF picture", "read /tmp/a.png:"),
            ("favicon.ico", b"\0\0\x01\0\x02\0\x10\x10\0\0\x01\0\x20\0".as_slice(), "an ICO picture", "read /tmp/favicon.png:"),
        ] {
            fs::write(dir.join(name), head).unwrap();
            let r = read_file(&c, &json!({ "path": name }));
            assert!(r.is_error && r.images.is_empty() && r.output.contains(&format!("{name} is {what}, a format models cannot look at")) && r.output.contains(how), "{}", r.output);
        }
        assert!([text.as_bytes(), b"\0\0\x01\0", b"\x89PNG\r\n\x1a\n", b"\0\0\0\x18ftypmp42\0\0\0\0", b""].iter().all(|b| other_picture(b).is_none()));
        // A real one is no picture for a model either.
        let r = read_file(&c, &json!({ "path": "it's.bmp" }));
        assert!(r.is_error && r.images.is_empty() && r.output.contains("read /tmp/it's.png:") && r.output.contains("$env:TEMP 'it''s.png'"), "{}", r.output);
        let _ = fs::remove_dir_all(dir);
    }

    /// A picture written into a page: whoever saw the beginning of that line
    /// does not know what it replaces.
    #[test]
    fn a_line_shown_in_part_was_not_seen() {
        let dir = tmp();
        let sc = scope(&dir);
        let reader = uuid::Uuid::new_v4().to_string();
        let c = cx(&sc, &reader);
        let page = format!("<p>đầu</p>\n<img src=\"data:image/png;base64,{}\">\n<p>cuối</p>\n", "A".repeat(24_000));
        fs::write(dir.join("page.html"), &page).unwrap();
        assert!(read_file(&c, &json!({ "path": "page.html" })).output.contains("more characters in this line]"));
        let write = |args: Value| write_file(&c, &args);
        let r = write(json!({ "path": "page.html", "content": "<p>mới</p>\n" }));
        assert!(r.is_error && r.output.contains("1 lines you have not seen would be gone:\n2| <img src="), "{}", r.output);
        assert_eq!(fs::read_to_string(dir.join("page.html")).unwrap(), page);
        assert!(!write(json!({ "path": "page.html", "confirm": true })).is_error);
        // An edit leaves it alone, and a page without such a line needs no question.
        fs::write(dir.join("b.html"), &page).unwrap();
        read_file(&c, &json!({ "path": "b.html" }));
        assert!(!edit_file(&c, &json!({ "path": "b.html", "old_text": "đầu", "new_text": "ĐẦU" })).is_error);
        assert!(write(json!({ "path": "b.html", "content": "x\n" })).is_error);
        fs::write(dir.join("c.html"), "<p>dòng</p>\n".repeat(200)).unwrap();
        read_file(&c, &json!({ "path": "c.html" }));
        let r = write(json!({ "path": "c.html", "content": "x\n" }));
        assert!(!r.is_error && !r.output.contains("gone"), "{}", r.output);
        let _ = fs::remove_dir_all(dir);
    }

    /// Two rows from an old program that differ in a broken byte only look the
    /// same: they are asked about like any text that is there twice.
    #[test]
    fn rows_that_differ_in_a_broken_byte_look_the_same() {
        let dir = tmp();
        let sc = scope(&dir);
        let reader = uuid::Uuid::new_v4().to_string();
        let c = cx(&sc, &reader);
        let p = dir.join("so.csv");
        let head = "Tên hàng;Đơn giá\nMận;5\n".as_bytes();
        let rows = |rows: &[u8]| [head, rows].concat();
        // (By `edit_file`, then by a patch.)
        let edit = |patch: bool, old: &str, new: &str, more: Value| {
            fs::write(&p, rows(b"B\xE1n;10\nB\xE0n;10\ngi\xE1;7\n")).unwrap();
            let mut args = json!({ "path": "so.csv", "old_text": old, "new_text": new });
            args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let r = if patch { super::super::patch::apply_patch(&c, &json!({ "edits": [args] })) } else { edit_file(&c, &args) };
            (r, fs::read(&p).unwrap())
        };
        for patch in [false, true] {
            let (r, _) = edit(patch, "B\u{fffd}n;10", "B\u{fffd}n;12", json!({}));
            assert!(r.is_error && r.output.contains("appears 2 times in so.csv (lines 3, 4)"), "{}", r.output);
            // The line that is named; all of them, each with its own byte.
            let cases: [(Value, &[u8]); 3] = [
                (json!({ "line_hint": 3 }), b"B\xE1n;12\nB\xE0n;10\ngi\xE1;7\n"),
                (json!({ "line_hint": 4 }), b"B\xE1n;10\nB\xE0n;12\ngi\xE1;7\n"),
                (json!({ "replace_all": true }), b"B\xE1n;12\nB\xE0n;12\ngi\xE1;7\n"),
            ];
            for (more, want) in cases {
                let (r, now) = edit(patch, "B\u{fffd}n;10", "B\u{fffd}n;12", more.clone());
                assert!(!r.is_error && now == rows(want), "{more}: {}", r.output);
            }
            // What is there once needs no line.
            let (r, now) = edit(patch, "n;10\ngi\u{fffd};7", "n;10\n1\ngi\u{fffd};8", json!({}));
            assert!(!r.is_error && now == rows(b"B\xE1n;10\nB\xE0n;10\n1\ngi\xE1;8\n"), "{}", r.output);
            // A sign that stands for no byte of the file is written, and said.
            let (r, now) = edit(patch, "gi\u{fffd};7", "gi\u{fffd};7\nm\u{fffd}i;1", json!({}));
            assert!(!r.is_error && r.output.contains("1 \u{fffd} in your text could not be matched") && now == rows(b"B\xE1n;10\nB\xE0n;10\ngi\xE1;7\nm\xEF\xBF\xBDi;1\n"), "{}", r.output);
        }
        // The lines around a hunk of patch text may hold such a byte, too.
        let r = super::super::patch::apply_patch(&c, &json!({ "patch": "*** Begin Patch\n*** Update File: so.csv\n@@\n gi\u{fffd};7\n-m\u{fffd}i;1\n+moi;1\n*** End Patch" }));
        assert!(!r.is_error && fs::read(&p).unwrap() == rows(b"B\xE1n;10\nB\xE0n;10\ngi\xE1;7\nmoi;1\n"), "{}", r.output);
        let _ = fs::remove_dir_all(dir);
    }

    /// The whole of such a file sent back, in another order and with other prices:
    /// each `�` is again the byte it was shown for.
    #[test]
    fn a_whole_write_keeps_broken_bytes() {
        let dir = tmp();
        let sc = scope(&dir);
        let reader = uuid::Uuid::new_v4().to_string();
        let c = cx(&sc, &reader);
        let p = dir.join("so.csv");
        fs::write(&p, ["Tên hàng;Đơn vị\nMận;5\n".as_bytes(), b"gi\xE1;10\nB\xE0n;7\n"].concat()).unwrap();
        let r = read_file(&c, &json!({ "path": "so.csv" }));
        assert!(r.output.contains("gi\u{fffd};10") && r.output.contains("stays as it is"), "{}", r.output);
        let r = write_file(&c, &json!({ "path": "so.csv", "content": "Tên hàng;Đơn vị\nB\u{fffd}n;8\ngi\u{fffd};10\nMận;5\n" }));
        assert!(!r.is_error && r.output.starts_with("Wrote") && !r.output.contains("could not be matched"), "{}", r.output);
        let now = ["Tên hàng;Đơn vị\n".as_bytes(), b"B\xE0n;8\ngi\xE1;10\n", "Mận;5\n".as_bytes()].concat();
        assert_eq!(fs::read(&p).unwrap(), now);
        // The same once more changes nothing.
        assert!(write_file(&c, &json!({ "path": "so.csv", "content": "Tên hàng;Đơn vị\nB\u{fffd}n;8\ngi\u{fffd};10\nMận;5\n" })).output.contains("already has exactly this content"));
        // What cannot be told is said, and a file without such bytes is not asked about.
        let r = write_file(&c, &json!({ "path": "so.csv", "content": "Tên hàng;Đơn vị\nG\u{fffd}o;8\nMận;5\n" }));
        assert!(!r.is_error && r.output.contains("\n(1 \u{fffd} in your text could not be matched") && fs::read_to_string(&p).unwrap().contains("G\u{fffd}o;8"), "{}", r.output);
        assert!(!write_file(&c, &json!({ "path": "b.txt", "content": "\u{fffd}\n" })).output.contains("matched"));
        let _ = fs::remove_dir_all(dir);
    }

    /// One call that changes a line at the top and one at the bottom has not read
    /// what is between them; what was read before stays known.
    #[test]
    fn lines_between_two_far_changes_are_not_read() {
        let dir = tmp();
        let sc = scope(&dir);
        let text: String = (1..=2_500).map(|i| if i == 3 || i == 2_490 { "MARK\n".to_string() } else { format!("{i}\n") }).collect();
        let after = |read: Value| {
            let reader = uuid::Uuid::new_v4().to_string();
            let c = cx(&sc, &reader);
            fs::write(dir.join("long.txt"), &text).unwrap();
            read_file(&c, &read);
            assert!(!edit_file(&c, &json!({ "path": "long.txt", "old_text": "MARK", "new_text": "DONE", "replace_all": true })).is_error);
            write_file(&c, &json!({ "path": "long.txt", "content": "only this\n" }))
        };
        let r = after(json!({ "path": "long.txt", "offset": 1000, "limit": 100 }));
        assert!(r.is_error && r.output.contains("2398 lines you have not seen would be gone:\n1| 1\n2| 2\n4| 4"), "{}", r.output);
        let r = after(json!({ "path": "long.txt", "limit": 3000 }));
        assert!(!r.is_error, "{}", r.output);
        // Code, where `}` stands everywhere: what was read before the change and the
        // rest, read after it, are the whole file.
        let code = text.lines().enumerate().map(|(i, l)| if i % 5 == 4 && l != "MARK" { "}\n".to_string() } else { format!("{l}\n") }).collect::<String>();
        for rest in [false, true] {
            let reader = uuid::Uuid::new_v4().to_string();
            let c = cx(&sc, &reader);
            fs::write(dir.join("code.rs"), &code).unwrap();
            read_file(&c, &json!({ "path": "code.rs", "limit": 1000 }));
            assert!(!edit_file(&c, &json!({ "path": "code.rs", "old_text": "MARK", "new_text": "DONE", "replace_all": true })).is_error);
            if rest {
                read_file(&c, &json!({ "path": "code.rs", "offset": 1001, "limit": 2000 }));
            }
            let r = write_file(&c, &json!({ "path": "code.rs", "content": "only this\n" }));
            assert_eq!(r.is_error, !rest, "{}", r.output);
            assert!(rest || r.output.contains("1202 lines you have not seen would be gone:\n1001| 1001\n"), "{}", r.output);
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// Windows PowerShell reads a script without the mark in an old code page,
    /// where the letters of `Đồng` hold a quotation mark.
    #[test]
    fn a_script_gets_its_mark_with_its_first_accent() {
        let dir = tmp();
        let sc = scope(&dir);
        let reader = uuid::Uuid::new_v4().to_string();
        let c = cx(&sc, &reader);
        let marked = |f: &str| fs::read(dir.join(f)).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]);
        for f in ["a.ps1", "b.ps1", "c.ps1", "d.py"] {
            fs::write(dir.join(f), "Write-Host \"Total\"\r\n").unwrap();
            read_file(&c, &json!({ "path": f }));
        }
        let new = "Write-Host \"Đồng bộ xong: $n\"";
        for f in ["a.ps1", "d.py"] {
            let r = edit_file(&c, &json!({ "path": f, "old_text": "Write-Host \"Total\"", "new_text": new }));
            assert!(!r.is_error && fs::read_to_string(dir.join(f)).unwrap().ends_with(&format!("{new}\r\n")), "{}", r.output);
        }
        assert!(!write_file(&c, &json!({ "path": "b.ps1", "content": format!("{new}\n") })).is_error);
        assert!(!edit_file(&c, &json!({ "path": "c.ps1", "old_text": "Total", "new_text": "Sum" })).is_error);
        assert_eq!(["a.ps1", "b.ps1", "c.ps1", "d.py"].map(marked), [true, true, false, false]);
        // What was written is what the conversation knows.
        let r = edit_file(&c, &json!({ "path": "a.ps1", "old_text": "xong", "new_text": "rồi" }));
        assert!(!r.is_error && !r.output.contains("those changes are kept") && marked("a.ps1"), "{}", r.output);
        let edits = json!([{ "path": "e.ps1", "action": "create", "new_text": "$n = 1\n" }, { "path": "e.ps1", "action": "append", "new_text": format!("{new}\n") }]);
        let r = super::super::patch::apply_patch(&c, &json!({ "edits": edits }));
        assert!(!r.is_error && marked("e.ps1"), "{}", r.output);
        let _ = fs::remove_dir_all(dir);
    }

    /// Excel reads a table without the mark in an old code page: "Giá" is
    /// "GiÃ¡" there, and stays so once it is saved.
    #[test]
    fn a_new_table_with_accents_opens_in_excel() {
        let (dir, other) = (tmp(), tmp());
        let sc = scope(&dir);
        let (reader, second) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());
        let c = cx(&sc, &reader);
        let patch = |edits: Value| super::super::patch::apply_patch(&c, &json!({ "edits": edits }));
        let holds = |f: &str, mark: bool, text: &str| assert!(fs::read(dir.join(f)).unwrap() == [if mark { b"\xEF\xBB\xBF".as_slice() } else { b"".as_slice() }, text.as_bytes()].concat(), "{f}");
        const SAID: &str = "in UTF-8 with a byte order mark: Excel opens it";
        let text = "Tên,Giá\nNguyễn,150000\n";
        for f in ["bang-gia.csv", "B.TSV"] {
            let r = write_file(&c, &json!({ "path": f, "content": text }));
            assert!(!r.is_error && r.output.contains(&format!("(2 lines), {SAID}")), "{}", r.output);
            holds(f, true, text);
        }
        let r = patch(json!([{ "path": "hai.csv", "action": "create", "new_text": text }, { "path": "ba.csv", "action": "create", "new_text": "Ten,Gia\n" }, { "path": "ba.csv", "action": "append", "new_text": "Lê,2\n" }]));
        assert!(!r.is_error && r.output.matches(SAID).count() == 2, "{}", r.output);
        holds("hai.csv", true, text);
        holds("ba.csv", true, "Ten,Gia\nLê,2\n");

        // Nobody sees the mark, and nothing takes it away or writes it twice.
        let seen = read_file(&cx(&sc, &second), &json!({ "path": "bang-gia.csv" })).output;
        assert!(seen.starts_with("1| Tên,Giá\n"), "{seen}");
        assert!(grep(&sc, &json!({ "pattern": "^Tên,Giá$" })).output.contains("bang-gia.csv:1"));
        for same in [text.to_string(), format!("\u{feff}{text}")] {
            let r = write_file(&c, &json!({ "path": "bang-gia.csv", "content": same }));
            assert!(r.output.contains("already has exactly this content"), "{}", r.output);
        }
        let r = edit_file(&c, &json!({ "path": "bang-gia.csv", "old_text": "Tên,Giá", "new_text": "Tên,Giá bán" }));
        assert!(!r.is_error && !r.output.contains(SAID) && !r.file_edits[0].to_string().contains('\u{feff}'), "{}", r.output);
        assert!(!patch(json!([{ "path": "bang-gia.csv", "action": "append", "new_text": "Lan,1\n" }])).is_error);
        holds("bang-gia.csv", true, "Tên,Giá bán\nNguyễn,150000\nLan,1\n");
        let r = write_file(&c, &json!({ "path": "bang-gia.csv", "content": "Mã\n" }));
        assert!(!r.is_error && !r.output.contains(SAID), "{}", r.output);
        holds("bang-gia.csv", true, "Mã\n");

        // It comes with the first accent; a table that has some without it keeps
        // what it has; one from an old code page that cannot stay so is a new one.
        assert!(!write_file(&c, &json!({ "path": "tron.csv", "content": "Ten,Gia\n" })).output.contains(SAID));
        holds("tron.csv", false, "Ten,Gia\n");
        let r = edit_file(&c, &json!({ "path": "tron.csv", "old_text": "Ten", "new_text": "Tên" }));
        assert!(!r.is_error && r.output.contains(&format!("; now {SAID}")), "{}", r.output);
        holds("tron.csv", true, "Tên,Gia\n");
        fs::write(dir.join("rong.csv"), "").unwrap();
        assert!(!write_file(&c, &json!({ "path": "rong.csv", "content": text })).is_error);
        holds("rong.csv", true, text);
        fs::write(dir.join("cua-ho.csv"), text).unwrap();
        assert!(!edit_file(&c, &json!({ "path": "cua-ho.csv", "old_text": "150000", "new_text": "1" })).output.contains(SAID));
        assert!(!patch(json!([{ "path": "cua-ho.csv", "action": "append", "new_text": "Lê,2\n" }])).output.contains(SAID));
        holds("cua-ho.csv", false, "Tên,Giá\nNguyễn,1\nLê,2\n");
        fs::write(dir.join("cu.csv"), b"caf\xE9,1\n").unwrap();
        read_file(&c, &json!({ "path": "cu.csv" }));
        assert!(write_file(&c, &json!({ "path": "cu.csv", "content": text })).output.contains(SAID));
        holds("cu.csv", true, text);

        // One script beside it, or a folder with some, makes no project.
        fs::create_dir_all(dir.join("cu")).unwrap();
        for f in ["tinh.py", "xem.html", "cu/loc.ps1"] {
            fs::write(dir.join(f), "").unwrap();
        }
        assert!(write_file(&c, &json!({ "path": "moi.csv", "content": text })).output.contains(SAID));
        holds("moi.csv", true, text);

        // Programs would take the mark for a part of the first name: none in a
        // real project, wherever the chat works, but then it is said once.
        fs::create_dir_all(other.join("du-lieu")).unwrap();
        fs::write(other.join("package.json"), "{}").unwrap();
        let far = |f: &str, from: &Path, to: &Path| {
            let r = write_file(&cx(&WorkspaceScope::new(&from.to_string_lossy(), false), &reader), &json!({ "path": to.join(f), "content": text }));
            let mark = fs::read(to.join(f)).unwrap() != text.as_bytes();
            assert!(!r.is_error && r.output.contains(SAID) == mark && r.output.contains("without a byte order mark, as the programs of this project want it: Excel would need one") != mark, "{}", r.output);
            mark
        };
        assert_eq!([far("a.csv", &other, &other), far("du-lieu/a.csv", &other, &other), far("b.csv", &dir, &other), far("c.csv", &other, &dir)], [false, false, false, true]);
        let r = edit_file(&cx(&scope(&other), &reader), &json!({ "path": "a.csv", "old_text": "150000", "new_text": "1" }));
        assert!(!r.is_error && !r.output.contains("byte order mark"), "{}", r.output);
        for d in [dir, other] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// A search in a long PDF says how far it came.
    #[test]
    fn a_long_pdf_is_not_said_to_be_searched_when_it_was_not() {
        use lopdf::{dictionary, Document, Object, Stream};
        let dir = tmp();
        let sc = scope(&dir);
        let mut doc = Document::with_version("1.5");
        let root = doc.new_object_id();
        let font = dictionary! { "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" } };
        let mut kids: Vec<Object> = Vec::new();
        for n in 1..=105 {
            let draws = format!("BT /F1 12 Tf 72 700 Td (page {n}{}) Tj ET", if n == 104 { " needle" } else { "" });
            let content = doc.add_object(Stream::new(dictionary! {}, draws.into_bytes()));
            kids.push(doc.add_object(dictionary! { "Type" => "Page", "Parent" => root, "Contents" => content }).into());
        }
        doc.objects.insert(root, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 105, "Resources" => dictionary! { "Font" => font } }));
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => root });
        doc.trailer.set("Root", catalog);
        doc.save(dir.join("long.pdf")).unwrap();
        let ask = |args: Value| grep(&sc, &args).output;
        let some = ask(json!({ "pattern": "needle", "glob": "*.pdf" }));
        assert!(some.starts_with("No matches found") && some.contains("(long.pdf: only pages 1-100 of 105 were searched; pages='101-105' goes on)"), "{some}");
        assert!(ask(json!({ "pattern": "page 7$", "glob": "*.pdf" })).contains("only pages 1-100 of 105"), "with a match there may be more, too");
        for args in [json!({ "pattern": "needle", "path": "long.pdf" }), json!({ "pattern": "needle", "glob": "*.pdf", "pages": "101-105" })] {
            let out = ask(args.clone());
            assert!(out.contains("[page=104,line=1]") && !out.contains("were searched"), "{args}: {out}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// Text under the name of a workbook is one nobody can open.
    #[test]
    fn text_is_no_workbook() {
        let dir = tmp();
        let sc = scope(&dir);
        let c = cx(&sc, "books");
        for (f, how) in [("báo cáo.xlsx", ".csv"), ("thư.docx", ".html"), ("a.pdf", "PDF"), ("a.png", ".svg"), ("a.zip", "Compress-Archive")] {
            let r = write_file(&c, &json!({ "path": f, "content": "Tháng,Doanh thu\n11,100\n" }));
            assert!(r.is_error && r.output.contains("was not written") && r.output.contains(how) && !dir.join(f).exists(), "{f}: {}", r.output);
        }
        assert!(!write_file(&c, &json!({ "path": "a.svg", "content": "<svg/>" })).is_error);
        // One that is text all the same.
        fs::write(dir.join("old.xls"), "<table></table>\n").unwrap();
        read_file(&c, &json!({ "path": "old.xls" }));
        assert!(no_text_format("old.xls", &dir.join("old.xls")).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn searches_leave_out_what_the_project_ignores() {
        let d = tmp();
        let sc = scope(&d);
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::create_dir_all(d.join("out")).unwrap();
        fs::write(d.join(".gitignore"), "out/\n*.log\n").unwrap();
        fs::write(d.join("out/bundle.js"), "needle only_here\n").unwrap();
        fs::write(d.join("a.js"), "needle\n").unwrap();
        fs::write(d.join("b.log"), "needle\n").unwrap();
        let r = grep(&sc, &json!({ "pattern": "needle", "output_mode": "files_with_matches" }));
        assert_eq!(r.output, "a.js");
        let r = grep(&sc, &json!({ "pattern": "needle", "output_mode": "files_with_matches", "include_ignored": true }));
        assert_eq!(r.output, "a.js\nb.log\nout/bundle.js");
        // Nothing else matches, or the folder is named: ignored files count.
        let r = grep(&sc, &json!({ "pattern": "only_here" }));
        assert!(r.output.contains("out/bundle.js:1") && r.output.contains(".gitignore"), "{}", r.output);
        assert!(grep(&sc, &json!({ "pattern": "needle", "path": "out" })).output.contains("bundle.js:1"));
        assert_eq!(find_files(&sc, &json!({ "glob": "*.js" })).output, "a.js");
        // Code that is no regex is searched as it is.
        fs::write(d.join("c.rs"), "call(\nfoo[\n").unwrap();
        let r = grep(&sc, &json!({ "pattern": "call(" }));
        assert!(r.output.contains("> 1| call(") && r.output.contains("as plain text"), "{}", r.output);
        // Many matches: one line each, and what did not fit is named.
        let many: String = (0..900).map(|i| format!("item {i} {}\n", "z".repeat(30))).collect();
        fs::write(d.join("many.txt"), many).unwrap();
        let r = grep(&sc, &json!({ "pattern": "^item", "head_limit": 100 }));
        assert!(r.output.contains("not shown: 800 more match(es) in many.txt (800)"), "{}", &r.output[r.output.len() - 300..]);
        let _ = fs::remove_dir_all(&d);
    }
}
