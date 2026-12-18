//! File tools: read_file (text, images, PDF, Office), write_file, edit_file,
//! list_dir, find_files and grep. Every path goes through
//! `resolve_scoped_path`, so the workspace boundary holds.

use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::docs;
use super::edit_match::{self, Pick};
use super::file_state::{self, Known};
use super::ignore::Ignore;
use super::text_file;
use super::{err, ok, ToolExecutionResult};
use crate::state::WorkspaceScope;
use crate::workspaces::{clean_win_path, resolve_scoped_path};

const MAX_CHARS: usize = 128_000;
const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_LIMIT: usize = 2000;
const MAX_PDF_PAGES: usize = 20;
const MAX_GREP_PDF_PAGES: usize = 100;
const MAX_RESULT_CHARS: usize = 12_000;
/// Characters of one line `read_file` shows, and `grep`.
const MAX_LINE_CHARS: usize = 2_000;
const GREP_LINE_CHARS: usize = 400;

pub const IGNORE_DIRS: &[&str] = &[
    ".git", "node_modules", "__pycache__", ".venv", "venv", "dist", "build", ".tox", ".mypy_cache",
    ".pytest_cache", ".ruff_cache", ".coverage", "htmlcov", "target", ".worktrees", ".worktree", ".nanobot",
    ".next", ".nuxt", ".svelte-kit", ".turbo", ".parcel-cache", ".gradle", ".vs", ".terraform",
];

fn ignored_dir(name: &str) -> bool {
    IGNORE_DIRS.contains(&name) || name.starts_with(".verify-")
}

fn s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn u(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
}

fn b(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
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
    } else if head.starts_with(b"BM") && head.len() > 14 {
        Some("image/bmp")
    } else {
        None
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
            for e in walk(&root, true) {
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
    if let Some(mime) = detect_image_mime(&bytes[..bytes.len().min(64)]) {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut r = ok(format!("(Image file: {raw})"));
        r.images.push(format!("data:{mime};base64,{b64}"));
        return r;
    }
    let range = format!("{offset}|{limit}");
    if !b(args, "force") && file_state::already_shown(cx.reader, &path, &range, hash) {
        return ok(format!("[File unchanged since you read these lines earlier in this conversation: {raw}. Use that text; force=true returns it again.]"));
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
    for (i, line) in lines.iter().enumerate().take(total).skip(offset - 1).take(limit) {
        let rendered = format!("{}| {}\n", i + 1, clip_line(line, MAX_LINE_CHARS));
        let size = rendered.chars().count();
        if size > left && end >= offset {
            break;
        }
        left = left.saturating_sub(size);
        out.push_str(&rendered);
        end = i + 1;
    }
    if end < total {
        out.push_str(&format!("\n(Showing lines {offset}-{end} of {total}. Use offset={} to continue.)", end + 1));
    } else {
        out.push_str(&format!("\n(End of file — {total} lines total)"));
    }
    if encoding == text_file::Encoding::Bytes {
        out.push_str("\n(Not UTF-8: accented characters may look wrong here; they stay as they are when you edit other text.)");
    }
    file_state::was_read(cx.reader, &path, &range, hash);
    ok(out)
}

fn read_pdf(path: &Path, pages: Option<&str>, room: usize) -> ToolExecutionResult {
    let ex = match docs::pdf_pages(path, pages, MAX_PDF_PAGES, room - 400) {
        Ok(e) => e,
        Err(e) if e.starts_with("failed") => return err(&format!("Error reading PDF: {e}")),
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
        let rendered = format!("{}| {}\n", i + 1, clip_line(&l.text, room / 2));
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
    let diff = unified_diff(old, new, 3, 400);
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

pub fn write_file(cx: &FileCtx, args: &Value) -> ToolExecutionResult {
    let Some(raw) = s(args, "path").filter(|p| !p.trim().is_empty()) else {
        return err("missing 'path'");
    };
    // A JSON file is sometimes sent as an object instead of its text.
    let content = match args.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(v @ (Value::Object(_) | Value::Array(_))) => format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default()),
        _ => return err("missing 'content'"),
    };
    let path = match resolve_scoped_path(raw, cx.scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    if path.is_dir() {
        return err(&format!("{raw} is a folder, not a file"));
    }
    let before = text_file::read(&path).ok();
    let existed = path.exists();
    let mut old_text = String::new();
    let (text, encoding) = match &before {
        Some(b) if !b.iter().all(u8::is_ascii_whitespace) => {
            match file_state::known(cx.reader, &path, file_state::hash(b)) {
                Known::Current => {}
                Known::Never => {
                    return err(&format!(
                        "{raw} exists already ({} lines) and you have not read it in this conversation. Read it first so nothing in it gets lost, then write; for a partial change use apply_patch or edit_file.",
                        b.iter().filter(|c| **c == b'\n').count().max(1)
                    ))
                }
                Known::Stale => return err(&format!("{raw} was changed on disk after you read it (by the user, a formatter or a command). Read it again before you overwrite it.")),
            }
            match text_file::decode(b) {
                Ok((old, enc)) => {
                    // Keep the file's own line breaks.
                    let text = if old.contains('\n') { edit_match::with_line_breaks(&content, edit_match::line_break(&old)) } else { content.clone() };
                    old_text = old;
                    (text, enc)
                }
                Err(_) => (content.clone(), text_file::Encoding::Utf8),
            }
        }
        _ => {
            let text = text_file::breaks_for_new(&path, &content);
            let enc = text_file::encoding_for_new(&path, &text);
            (text, enc)
        }
    };
    if let Some(line) = edit_match::omission(&text, "", &old_text) {
        return err(&super::patch::omission_error(raw, &line));
    }
    // New text an old code page cannot hold: the whole file becomes UTF-8.
    let bytes = text_file::encode(&text, encoding).unwrap_or_else(|_| text.as_bytes().to_vec());
    let hash = file_state::hash(&bytes);
    if before.as_deref() == Some(&bytes[..]) {
        file_state::was_written(cx.reader, &path, hash);
        return ok(format!("{} already has exactly this content; nothing changed.", clean_win_path(&path)));
    }
    if let Err(e) = text_file::write(&path, &bytes) {
        return err(&format!("failed to write {raw}: {}", text_file::explain(&e)));
    }
    file_state::was_written(cx.reader, &path, hash);
    let ev = file_edit(cx.call_id, "write_file", &path, &old_text, &text, !existed);
    let lines = text.lines().count();
    let mut r = ok(if existed {
        format!("Wrote {} ({lines} lines, +{}/-{})", clean_win_path(&path), ev["added"], ev["deleted"])
    } else {
        format!("Created {} ({lines} lines)", clean_win_path(&path))
    });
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
    let pick = Pick {
        all: b(args, "replace_all"),
        occurrence: u(args, "occurrence").map(|v| v as usize),
        line: u(args, "line_hint").map(|v| v as usize),
        expected: u(args, "expected_replacements").map(|v| v as usize),
        ..Pick::default()
    };
    if [pick.all, pick.occurrence.is_some(), pick.line.is_some()].iter().filter(|x| **x).count() > 1 {
        return err("occurrence, line_hint, and replace_all=true are mutually exclusive");
    }
    let path = match resolve_scoped_path(raw, cx.scope) {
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
    let out = match text_file::encode(&edited.text, encoding) {
        Ok(b) => b,
        Err(e) => return err(&format!("{raw}: {e}")),
    };
    let stale = file_state::known(cx.reader, &path, file_state::hash(&bytes)) == Known::Stale;
    if let Err(e) = text_file::write(&path, &out) {
        return err(&format!("failed to save {raw}: {}", text_file::explain(&e)));
    }
    file_state::was_written(cx.reader, &path, file_state::hash(&out));
    let mut note = if edited.count == 1 { format!("1 replacement at line {}", edited.first_line) } else { format!("{} replacements", edited.count) };
    if let Some(n) = edited.how.note() {
        note.push_str(&format!("; {n}"));
    }
    if stale {
        note.push_str("; the file had changed on disk since you last read it, and those changes are kept");
    }
    let mut r = ok(format!("Updated {} ({note})", clean_win_path(&path)));
    r.file_edits.push(file_edit(cx.call_id, "edit_file", &path, &existing, &edited.text, false));
    r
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
    let mut more = false;
    if b(args, "recursive") {
        for e in walk(&root, true) {
            if items.len() >= max {
                more = true;
                break;
            }
            let r = rel(&root, &e.path);
            items.push(if e.is_dir { format!("{r}/") } else { r });
        }
    } else {
        let Ok(rd) = fs::read_dir(&root) else {
            return err("failed to read directory");
        };
        let mut all: Vec<(bool, String)> = Vec::new();
        for e in rd.flatten() {
            let (dir, name) = (e.file_type().map(|t| t.is_dir()).unwrap_or(false), e.file_name().to_string_lossy().to_string());
            if dir && ignored_dir(&name) {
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
        out.push_str(&format!("\n\n(There but not listed: {})", hidden.join(", ")));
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
                // Character class: copy through to the closing bracket.
                if let Some(end) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let class: String = chars[i + 1..i + 1 + end].iter().collect();
                    let class = class.replacen('!', "^", usize::from(class.starts_with('!')));
                    re.push('[');
                    re.push_str(&class.replace('\\', "\\\\"));
                    re.push(']');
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

struct PathFilter {
    glob: Option<Regex>,
    exts: Option<Vec<&'static str>>,
}

impl PathFilter {
    fn from_args(args: &Value) -> Result<Self, String> {
        let glob = match s(args, "glob").filter(|g| !g.trim().is_empty()) {
            Some(g) => Some(glob_regex(g).ok_or_else(|| format!("invalid glob '{g}'"))?),
            None => None,
        };
        let exts = s(args, "type").filter(|t| !t.trim().is_empty()).map(type_exts);
        Ok(Self { glob, exts })
    }

    fn matches(&self, rel_path: &str, path: &Path) -> bool {
        if let Some(g) = &self.glob {
            if !g.is_match(rel_path) {
                return false;
            }
        }
        if let Some(exts) = &self.exts {
            let e = docs::ext_of(path);
            if !exts.iter().any(|x| *x == e) {
                return false;
            }
        }
        true
    }
}

pub struct Entry {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Everything below `root`, folders before their contents, in name order.
/// Build and tool folders are skipped, with `gitignore` also what the project
/// ignores. Links are not followed.
pub struct Walk {
    /// Entries still to give out, the next one last.
    stack: Vec<Entry>,
    ignore: Option<Ignore>,
}

pub fn walk(root: &Path, gitignore: bool) -> Walk {
    let mut w = Walk { stack: Vec::new(), ignore: gitignore.then(|| Ignore::for_walk(root)) };
    w.open(root);
    w
}

impl Walk {
    fn open(&mut self, dir: &Path) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut items: Vec<Entry> = rd
            .flatten()
            .filter_map(|e| {
                let t = e.file_type().ok()?;
                Some(Entry { path: e.path(), is_dir: t.is_dir() })
            })
            .filter(|e| !(e.is_dir && e.path.file_name().is_some_and(|n| ignored_dir(&n.to_string_lossy()))))
            .filter(|e| !self.ignore.as_ref().is_some_and(|i| i.ignored(&e.path, e.is_dir)))
            .collect();
        items.sort_by(|a, b| b.path.cmp(&a.path));
        self.stack.extend(items);
    }
}

impl Iterator for Walk {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        let e = self.stack.pop()?;
        if e.is_dir {
            if let Some(i) = self.ignore.as_mut() {
                i.enter(&e.path);
            }
            self.open(&e.path);
        }
        Some(e)
    }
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

fn cap_result(mut out: String) -> String {
    if out.len() > MAX_RESULT_CHARS {
        let mut cut = MAX_RESULT_CHARS;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        // Whole lines only.
        cut = out[..cut].rfind('\n').filter(|n| *n > cut / 2).unwrap_or(cut);
        out.truncate(cut);
        out.push_str("\n(output truncated due to size; narrow path, glob, or pattern)");
    }
    out
}

// ----------------------------------------------------------------- find_files

pub fn find_files(scope: &WorkspaceScope, args: &Value) -> ToolExecutionResult {
    let raw = s(args, "path").filter(|p| !p.trim().is_empty()).unwrap_or(".");
    let root = match crate::workspaces::resolve_read_path(raw, scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    if !root.is_dir() {
        return err(&format!("Not a directory: {raw}"));
    }
    let filter = match PathFilter::from_args(args) {
        Ok(f) => f,
        Err(e) => return err(&e),
    };
    let terms: Vec<String> = s(args, "query").unwrap_or("").split_whitespace().map(|t| t.to_lowercase().replace('\\', "/")).collect();
    let include_dirs = b(args, "include_dirs");
    let ignored_too = b(args, "include_ignored");
    let by_modified = s(args, "sort") == Some("modified");
    let limit = u(args, "head_limit").map(|v| v as usize).unwrap_or(200);
    let offset = u(args, "offset").unwrap_or(0) as usize;
    let collect = |gitignore: bool| {
        let mut found: Vec<(String, std::time::SystemTime)> = Vec::new();
        let started = std::time::Instant::now();
        for (n, e) in walk(&root, gitignore).enumerate() {
            if n > 500_000 || started.elapsed().as_secs() > 30 {
                break;
            }
            if e.is_dir && !include_dirs {
                continue;
            }
            let r = rel(&root, &e.path);
            let lower = r.to_lowercase();
            if !terms.iter().all(|t| lower.contains(t.as_str())) || !filter.matches(&r, &e.path) {
                continue;
            }
            let mt = if by_modified { fs::metadata(&e.path).ok().and_then(|m| m.modified().ok()).unwrap_or(std::time::UNIX_EPOCH) } else { std::time::UNIX_EPOCH };
            found.push((if e.is_dir { format!("{r}/") } else { r }, mt));
        }
        found
    };
    let mut found = collect(!ignored_too);
    let mut note = "";
    if found.is_empty() && !ignored_too {
        // Better an ignored file than "not there".
        found = collect(false);
        if !found.is_empty() {
            note = "\n\n(These are files the project's .gitignore excludes; nothing else matches.)";
        }
    }
    if by_modified {
        found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    } else {
        found.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    }
    if found.is_empty() {
        return ok("No files found".into());
    }
    let take = if limit == 0 { usize::MAX } else { limit };
    let page: Vec<&str> = found.iter().skip(offset).take(take).map(|(p, _)| p.as_str()).collect();
    let more = offset + page.len() < found.len();
    let mut out = page.join("\n");
    if let Some(n) = paginate_note(more, limit, offset, page.len()) {
        out.push_str(&format!("\n\n{n}"));
    }
    if more {
        out.push_str(&format!(" ({} in all)", found.len()));
    }
    out.push_str(note);
    ok(cap_result(out))
}

// ----------------------------------------------------------------------- grep

struct Line {
    no: usize,
    locator: String,
    text: String,
}

/// Lines of a searchable file: plain text, or extracted PDF/Office text.
fn searchable_lines(path: &Path, pages: Option<&str>) -> Result<Option<Vec<Line>>, String> {
    let ext = docs::ext_of(path);
    if ext == "pdf" {
        let (texts, _) = docs::pdf_page_texts(path, pages, MAX_GREP_PDF_PAGES)?;
        let mut out = Vec::new();
        let mut no = 0;
        for (idx, body) in texts {
            for (j, l) in body.lines().enumerate() {
                no += 1;
                out.push(Line { no, locator: format!("page={},line={}", idx + 1, j + 1), text: l.to_string() });
            }
        }
        return Ok(Some(out));
    }
    if docs::is_office(&ext) {
        return Ok(Some(docs::office_lines(path)?.into_iter().enumerate().map(|(i, l)| Line { no: i + 1, locator: l.locator, text: l.text }).collect()));
    }
    let Ok(bytes) = fs::read(path) else { return Ok(None) };
    if detect_image_mime(&bytes[..bytes.len().min(64)]).is_some() {
        return Ok(None);
    }
    match decode_text(&bytes) {
        Ok(t) => Ok(Some(t.lines().enumerate().map(|(i, l)| Line { no: i + 1, locator: String::new(), text: l.to_string() }).collect())),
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

pub fn grep(scope: &WorkspaceScope, args: &Value) -> ToolExecutionResult {
    let Some(pattern) = s(args, "pattern").filter(|p| !p.is_empty()) else {
        return err("missing 'pattern'");
    };
    let raw = s(args, "path").filter(|p| !p.trim().is_empty()).unwrap_or(".");
    let root = match crate::workspaces::resolve_read_path(raw, scope) {
        Ok(p) => p,
        Err((_, msg)) => return err(&msg),
    };
    if !root.exists() {
        return err(&not_found(raw, &root, scope));
    }
    let filter = match PathFilter::from_args(args) {
        Ok(f) => f,
        Err(e) => return err(&e),
    };
    let ci = b(args, "case_insensitive");
    let build = |p: &str| RegexBuilder::new(p).case_insensitive(ci).size_limit(10 << 20).build();
    let mut pattern_note = None;
    let re = match build(&if b(args, "fixed_strings") { regex::escape(pattern) } else { pattern.to_string() }) {
        Ok(r) => r,
        Err(e) => {
            // "foo(" or "[x": code copied as it is.
            let Ok(r) = build(&regex::escape(pattern)) else { return err(&format!("invalid regex: {e}")) };
            let why = e.to_string();
            let why = why.lines().last().unwrap_or("").trim().trim_start_matches("error: ").to_string();
            pattern_note = Some(format!("(the pattern is not a valid regex ({why}); searched for it as plain text)"));
            r
        }
    };
    let mode = s(args, "output_mode").unwrap_or("content");
    let limit = u(args, "head_limit").map(|v| v as usize).unwrap_or(250);
    let take = if limit == 0 { usize::MAX } else { limit };
    let offset = u(args, "offset").unwrap_or(0) as usize;
    let pages = s(args, "pages");

    let base = if root.is_file() { root.parent().map(Path::to_path_buf).unwrap_or_default() } else { root.clone() };
    let (mut skipped_binary, mut skipped_large) = (0usize, 0usize);
    let mut doc_error: Option<String> = None;
    let timed_out = std::cell::Cell::new(false);
    let started = std::time::Instant::now();

    // First the matches of every file, then the text around those shown.
    let mut hits: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    let mut scan = |gitignore: bool, hits: &mut Vec<(PathBuf, Vec<usize>)>| {
        let files: Box<dyn Iterator<Item = PathBuf>> = if root.is_file() {
            Box::new(std::iter::once(root.clone()))
        } else {
            Box::new(walk(&root, gitignore).filter(|e| !e.is_dir).map(|e| e.path).filter(|p| filter.matches(&rel(&root, p), p)))
        };
        let mut seen = 0usize;
        for path in files {
            if started.elapsed().as_secs() > 30 {
                timed_out.set(true);
                break;
            }
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let ext = docs::ext_of(&path);
            if size > if docs::is_document(&ext) { MAX_FILE_BYTES } else { 20 * 1024 * 1024 } {
                skipped_large += 1;
                continue;
            }
            let lines = match searchable_lines(&path, if ext == "pdf" { pages } else { None }) {
                Ok(Some(l)) => l,
                Ok(None) => {
                    skipped_binary += 1;
                    continue;
                }
                Err(e) => {
                    doc_error.get_or_insert_with(|| format!("{}: {e}", rel(&base, &path)));
                    continue;
                }
            };
            let found: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| re.is_match(&l.text)).map(|(i, _)| i).collect();
            if !found.is_empty() {
                seen += if mode == "content" { found.len() } else { 1 };
                hits.push((path, found));
                // Enough to fill the page and to know how many there are roughly.
                if seen > offset.saturating_add(take).saturating_add(2_000) {
                    break;
                }
            }
        }
    };
    let ignored_too = b(args, "include_ignored");
    scan(!ignored_too, &mut hits);
    let mut notes = Vec::new();
    if hits.is_empty() && !ignored_too && !root.is_file() && !timed_out.get() {
        scan(false, &mut hits);
        if !hits.is_empty() {
            notes.push("(only files the project's .gitignore excludes match)".to_string());
        }
    }
    notes.extend(pattern_note);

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
        let mut blocks: Vec<String> = Vec::new();
        // Files with matches that did not fit any more.
        let mut rest: Vec<(String, usize)> = Vec::new();
        for (path, found) in &hits {
            let mut todo = found.iter().copied().skip(skip).peekable();
            skip = skip.saturating_sub(found.len());
            let display = rel(&base, path);
            if todo.peek().is_none() {
                continue;
            }
            if shown >= take || chars > MAX_RESULT_CHARS {
                rest.push((display, todo.count()));
                continue;
            }
            let Ok(Some(lines)) = searchable_lines(path, if docs::ext_of(path) == "pdf" { pages } else { None }) else { continue };
            let mut block: Vec<String> = Vec::new();
            let mut last_shown: Option<usize> = None;
            while let Some(&h) = todo.peek() {
                if shown >= take || chars > MAX_RESULT_CHARS || h >= lines.len() {
                    break;
                }
                todo.next();
                let hi = (h + after).min(lines.len() - 1);
                let lo = h.saturating_sub(before);
                let start = match last_shown {
                    Some(ls) if lo <= ls + 1 => ls + 1,
                    _ => {
                        if !block.is_empty() {
                            blocks.push(block.join("\n"));
                            block = Vec::new();
                        }
                        let loc = if lines[h].locator.is_empty() { String::new() } else { format!(" [{}]", lines[h].locator) };
                        block.push(format!("{display}:{}{loc}", lines[h].no));
                        lo
                    }
                };
                for line in lines.iter().take(hi + 1).skip(start) {
                    let l = fmt_line(line, &re, re.is_match(&line.text));
                    chars += l.len() + 1;
                    block.push(l);
                }
                last_shown = Some(hi.max(last_shown.unwrap_or(0)));
                shown += 1;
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
        let page: Vec<&(PathBuf, Vec<usize>)> = hits.iter().skip(offset).take(take).collect();
        returned = page.len();
        more = offset + returned < hits.len();
        out = page.iter().map(|(p, f)| if mode == "count" { format!("{}:{}", rel(&base, p), f.len()) } else { rel(&base, p) }).collect::<Vec<_>>().join("\n");
        if mode == "count" && !page.is_empty() {
            notes.push(format!("(total matches: {} in {} files)", page.iter().map(|c| c.1.len()).sum::<usize>(), page.len()));
        }
    }
    if out.is_empty() {
        out = format!("No matches found for pattern '{pattern}' in {raw}");
    }
    if let Some(n) = paginate_note(more, limit, offset, returned) {
        notes.push(n);
    }
    if timed_out.get() {
        notes.push("(stopped after 30 s: the folder is large; narrow path or glob)".into());
    }
    if skipped_binary > 0 {
        notes.push(format!("(skipped {skipped_binary} binary/unreadable files)"));
    }
    if skipped_large > 0 {
        notes.push(format!("(skipped {skipped_large} large files)"));
    }
    if let Some(e) = doc_error {
        notes.push(format!("(first document error: {e})"));
    }
    let mut out = cap_result(out);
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
        assert_eq!(r.output, "No files found");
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
        let r = write(&c, "x");
        assert!(r.is_error && r.output.contains("have not read it"), "{}", r.output);
        assert!(!read_file(&c, &json!({ "path": "notes.md" })).is_error);
        // Another reader of the same file did not see it.
        assert!(write(&cx(&sc, "reader-b"), "x").is_error);
        let r = write(&c, "one\n2\n");
        assert!(!r.is_error, "{}", r.output);
        assert_eq!(fs::read_to_string(&p).unwrap(), "one\r\n2\r\n", "the file keeps its line breaks");
        assert_eq!(r.file_edits.len(), 1);
        // Its own write is known; a change from outside is not.
        assert!(!write(&c, "one\n3\n").is_error);
        fs::write(&p, "the user's text\n").unwrap();
        let r = write(&c, "x");
        assert!(r.is_error && r.output.contains("changed on disk"), "{}", r.output);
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
