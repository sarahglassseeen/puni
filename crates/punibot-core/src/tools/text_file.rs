//! Text files as they are on disk: their encoding survives an edit, new files
//! get the one Windows programs expect, a file another program holds for a
//! moment (virus scanner, editor) is tried again, and a write that fails leaves
//! what was there.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::coding::project::{detect, git_root};
use crate::state::WorkspaceScope;
use crate::workspaces::{canonical, clean_win_path, is_agent_workspace, path_is_within};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    /// UTF-8 with some bytes that are none (a log cut inside a letter, one row
    /// from an old program): each became a character of its own ([`is_broken`])
    /// and goes back as it was.
    Broken,
    /// Not UTF-8: every byte became one character and goes back as it was.
    Bytes,
}

/// Where a broken byte is kept: at the far end of what is private.
const BROKEN: u32 = 0x10_F700;
/// How one is shown.
const GONE: char = '\u{fffd}';

fn is_broken(c: char) -> bool {
    (BROKEN..BROKEN + 256).contains(&(c as u32))
}

/// Letters of several bytes in `bytes`, and bytes that belong to no character.
pub fn weigh(bytes: &[u8]) -> (usize, usize) {
    bytes.utf8_chunks().fold((0, 0), |(good, bad), c| (good + c.valid().chars().filter(|c| !c.is_ascii()).count(), bad + c.invalid().len()))
}

/// Text of a file as it is shown: a broken byte as `�`.
pub fn readable(text: String) -> String {
    // (Such a character begins with this byte.)
    if text.as_bytes().contains(&0xF4) && text.contains(is_broken) { text.replace(is_broken, "\u{fffd}") } else { text }
}

/// `�`, or one of the bytes it stands for.
fn is_sign(c: char) -> bool {
    c == GONE || is_broken(c)
}

fn of_word(c: char) -> bool {
    c.is_alphanumeric() || is_sign(c)
}

/// Where the broken bytes of `text` stand in it as it is shown ([`readable`]):
/// there each of them is one byte shorter.
pub fn broken_at(text: &str) -> Vec<usize> {
    if !text.as_bytes().contains(&0xF4) {
        return Vec::new();
    }
    text.char_indices().filter(|(_, c)| is_broken(*c)).enumerate().map(|(n, (at, _))| at - n).collect()
}

/// Parts of a text with such a sign, by how they are shown: all of them, in their
/// order, and whether they are one and the same.
type Alike<'a> = HashMap<String, (Vec<&'a str>, bool)>;

fn alike<'a>(parts: impl Iterator<Item = &'a str>) -> Alike<'a> {
    let mut out = Alike::new();
    for part in parts.filter(|p| p.contains(is_sign)) {
        let (all, same) = out.entry(readable(part.to_string())).or_insert_with(|| (Vec::new(), true));
        all.push(part);
        *same &= all[0] == part;
    }
    out
}

/// `text` by somebody who saw the broken bytes of `hay` as `�`, with those bytes
/// again: in every line that looks like one of `hay`, else in every word. What
/// looks like none, or like two that differ, stays as it came.
pub fn restored(hay: &str, text: &str) -> String {
    in_words(hay, &in_lines(hay, text))
}

/// The lines of [`restored`].
fn in_lines(hay: &str, text: &str) -> String {
    if !text.contains(GONE) || !hay.contains(is_broken) {
        return text.to_string();
    }
    let (lines, sent) = (alike(hay.lines()), alike(text.lines()));
    let mut turn: HashMap<String, usize> = HashMap::new();
    let line = |l: &str| -> String {
        // (One that has a byte of its own again may only look like another.)
        if !l.contains(GONE) || l.contains(is_broken) {
            return l.to_string();
        }
        let (body, end) = l.strip_suffix('\r').map_or((l, ""), |b| (b, "\r"));
        let look = readable(body.to_string());
        let Some((all, same)) = lines.get(&look) else { return l.to_string() };
        let n = turn.entry(look.clone()).or_default();
        *n += 1;
        // As many as there were, and none of them still there: each is the one it was.
        let back = |s: &(Vec<&str>, bool)| s.0.len() == all.len() && !s.0.iter().any(|l| l.contains(is_broken));
        let own = if *same { all.first() } else { all.get(*n - 1).filter(|_| sent.get(&look).is_some_and(back)) };
        own.map_or_else(|| l.to_string(), |own| format!("{own}{end}"))
    };
    text.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

/// The words of [`restored`].
fn in_words(hay: &str, text: &str) -> String {
    if !text.contains(GONE) || !hay.contains(is_broken) {
        return text.to_string();
    }
    let words = alike(hay.split(|c: char| !of_word(c)));
    let mend = |part: &str| {
        let w = part.trim_end_matches(|c: char| !of_word(c));
        match words.get(&readable(w.to_string())) {
            Some((all, true)) if w.contains(GONE) => format!("{}{}", all[0], &part[w.len()..]),
            _ => part.to_string(),
        }
    };
    let line = |l: &str| if l.contains(GONE) { l.split_inclusive(|c: char| !of_word(c)).map(mend).collect::<String>() } else { l.to_string() };
    text.split_inclusive('\n').map(line).collect()
}

/// [`restored`] for what takes the place of `gone`, a part of a file that held `was`
/// when it was shown. A line that is changed keeps the bytes of its words, else it has
/// the old ones in their order. One that comes in is looked for among all lines of
/// `was` before the words around it are asked: those may only look the same.
pub fn restored_at(was: &str, gone: &str, text: &str) -> String {
    if !text.contains(GONE) {
        return text.to_string();
    }
    let look = |l: &str| readable(l.trim_end_matches('\r').to_string());
    let signs = |t: &str| t.chars().filter(|c| is_sign(*c)).collect::<Vec<char>>();
    let mut own = signs(gone).into_iter();
    let mut in_order = |t: &str, may: bool| -> String { t.chars().map(|c| if is_sign(c) { own.next().filter(|_| may && c == GONE).unwrap_or(c) } else { c }).collect() };
    // The same words in the same order: each line is the one it was, with another price.
    // (Unless the lines themselves have only changed places.)
    let words = |t: &str| look(t).split(|c: char| !of_word(c)).filter(|w| w.contains(GONE)).map(str::to_string).collect::<Vec<_>>();
    let sorted = |t: &str| {
        let mut all: Vec<String> = t.lines().map(look).collect();
        all.sort_unstable();
        all
    };
    if words(gone) == words(text) && sorted(gone) != sorted(text) {
        return in_order(text, true);
    }
    let (sent, near, rows) = (alike(text.lines()), alike(gone.lines()), alike(was.lines()));
    let left: Vec<&str> = gone.lines().filter(|l| !sent.contains_key(&look(l))).collect();
    let text = in_lines(was, &in_words(&left.join("\n"), &in_lines(gone, text)));
    let as_many = signs(gone).len() == signs(&text).len();
    let line = |l: &str| -> String {
        // (The lines of the file that look like this one differ: nobody knows which it is.)
        let unclear = !l.contains(is_broken) && rows.contains_key(&look(l)) && !near.contains_key(&look(l));
        if unclear { in_order(l, false) } else { in_order(&in_words(gone, l), as_many) }
    };
    in_words(was, &text.split('\n').map(line).collect::<Vec<_>>().join("\n"))
}

/// What to say when `�` itself went into a file whose broken bytes are shown so.
pub fn signs_note(old: &str, new: &str) -> Option<String> {
    let count = |t: &str| t.matches(GONE).count();
    let more = count(new).saturating_sub(count(old));
    (more > 0 && old.contains(is_broken))
        .then(|| format!("{more} \u{fffd} in your text could not be matched with a broken byte of the old file (no line or word there looks so, or several that differ): the sign itself was written"))
}

/// Decodes file bytes; binary data is refused.
pub fn decode(bytes: &[u8]) -> Result<(String, Encoding), &'static str> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(t) = std::str::from_utf8(rest) {
            return Ok((t.to_string(), Encoding::Utf8Bom));
        }
        // A broken byte in it: as without the mark, which stays in front.
    }
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16(&units).map_err(|_| "invalid UTF-16")
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true).map(|t| (t, Encoding::Utf16Le));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false).map(|t| (t, Encoding::Utf16Be));
    }
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err("binary");
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok((s.to_string(), Encoding::Utf8)),
        // An old code page has hardly a letter that is one in UTF-8, too.
        Err(_) if matches!(weigh(bytes), (good, bad) if good > bad) => {
            let mut text = String::with_capacity(bytes.len() + 16);
            for c in bytes.utf8_chunks() {
                text.push_str(c.valid());
                text.extend(c.invalid().iter().filter_map(|b| char::from_u32(BROKEN + *b as u32)));
            }
            Ok((text, Encoding::Broken))
        }
        Err(_) => Ok((bytes.iter().map(|&c| c as char).collect(), Encoding::Bytes)),
    }
}

/// The bytes of `text` in `enc`.
pub fn encode(text: &str, enc: Encoding) -> Result<Vec<u8>, String> {
    let utf16 = |bom: [u8; 2], le: bool| {
        let mut out = bom.to_vec();
        for u in text.encode_utf16() {
            out.extend(if le { u.to_le_bytes() } else { u.to_be_bytes() });
        }
        out
    };
    Ok(match enc {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Bom => {
            let mut out = vec![0xEF, 0xBB, 0xBF];
            out.extend_from_slice(text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes());
            out
        }
        Encoding::Utf16Le => utf16([0xFF, 0xFE], true),
        Encoding::Utf16Be => utf16([0xFE, 0xFF], false),
        Encoding::Broken => {
            let mut out = Vec::with_capacity(text.len());
            for c in text.chars() {
                if is_broken(c) {
                    out.push((c as u32 - BROKEN) as u8);
                } else {
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
            }
            out
        }
        Encoding::Bytes => {
            let mut out = Vec::with_capacity(text.len());
            for c in text.chars() {
                let b = u8::try_from(c as u32).map_err(|_| {
                    format!("the file uses an old single-byte code page that has no '{c}'. Convert the file to UTF-8 first (or keep to characters it has).")
                })?;
                out.push(b);
            }
            out
        }
    })
}

/// Whether `path` lies among programs, which would take a byte order mark for a
/// part of the first column's name: in a repository, or where a project is built,
/// also below the folder the chat works in. A script beside a table proves
/// nothing: it may be the one PUNI made on its way to it.
fn for_programs(path: &Path, scope: &WorkspaceScope) -> bool {
    let (path, project) = (PathBuf::from(clean_win_path(path)), Path::new(&scope.project_path));
    let built = |dir: &Path| git_root(dir).is_some() || !detect(dir).is_empty();
    path.parent().is_some_and(built) || !is_agent_workspace(project) && (path_is_within(project, &path) || path_is_within(&canonical(project), &path)) && built(project)
}

/// Encoding for a file that does not exist yet. Windows PowerShell 5.1 reads
/// scripts without a byte order mark as ANSI, and so does Excel with a table
/// that is opened by a double click; the script host knows no UTF-8 at all:
/// accents would come out broken.
pub fn encoding_for_new(path: &Path, text: &str, scope: &WorkspaceScope) -> Encoding {
    if text.is_ascii() {
        return Encoding::Utf8;
    }
    match ext(path).as_str() {
        "ps1" | "psm1" | "psd1" => Encoding::Utf8Bom,
        "csv" | "tsv" if !for_programs(path, scope) => Encoding::Utf8Bom,
        "vbs" => Encoding::Utf16Le,
        _ => Encoding::Utf8,
    }
}

/// Encoding for the `new` text of a file that held `old` in `enc`: with its
/// first accent such a script or table needs the mark, too. One that had accents
/// without it stays as it is, for PowerShell 7 and other programs read it so.
pub fn encoding_after(path: &Path, old: &str, enc: Encoding, new: &str, scope: &WorkspaceScope) -> Encoding {
    if enc == Encoding::Utf8 && old.is_ascii() { encoding_for_new(path, new, scope) } else { enc }
}

/// What to say of a table that has just got its mark, for a program that is
/// written for it has to know; or its first accents without one ([`for_programs`]),
/// for the user may want to open it in Excel all the same.
pub fn mark_note(path: &Path, before: Option<&[u8]>, after: &[u8]) -> Option<&'static str> {
    if !matches!(ext(path).as_str(), "csv" | "tsv") {
        return None;
    }
    let marked = |b: &[u8]| b.starts_with(&[0xEF, 0xBB, 0xBF]);
    let accents = |b: &[u8]| !b.is_ascii() && std::str::from_utf8(b).is_ok();
    match (marked(after), before) {
        (true, before) => (!before.is_some_and(marked)).then_some("in UTF-8 with a byte order mark: Excel opens it with its accents, a program reads it as utf-8-sig"),
        (false, before) => (accents(after) && !before.is_some_and(accents)).then_some("in UTF-8 without a byte order mark, as the programs of this project want it: Excel would need one to show its accents"),
    }
}

/// `text` with the line breaks a new file of this kind needs (`cmd.exe`
/// misreads labels in batch files with bare LF).
pub fn breaks_for_new(path: &Path, text: &str) -> String {
    match ext(path).as_str() {
        "bat" | "cmd" => super::edit_match::with_line_breaks(text, "\r\n"),
        _ => text.to_string(),
    }
}

fn ext(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// "Being used by another process" and friends: worth a second try.
fn busy(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32 | 33)) || (cfg!(windows) && e.raw_os_error() == Some(1224))
}

fn patient<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut wait = 40;
    loop {
        match f() {
            Err(e) if busy(&e) && wait < 700 => {
                std::thread::sleep(Duration::from_millis(wait));
                wait *= 2;
            }
            r => return r,
        }
    }
}

pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    patient(|| fs::read(path))
}

/// What a file holds; `None` only when there is none. One that is there and
/// cannot be read is an error: taken for a new file, it would be written over.
pub fn read_if_there(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }
}

pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    put(path, bytes, None, true)
}

/// [`write`] for a caller who has looked: `before` is what he found there
/// (`None`: no file). What has changed or come to be since then stays.
pub fn write_whole(path: &Path, bytes: &[u8], before: Option<&[u8]>) -> io::Result<()> {
    put(path, bytes, Some(before), true)
}

/// [`write`] for somebody nobody has judged, an agent that has PUNI write for
/// it: a file PUNI holds, the owner's rules above all, stays shut to it.
pub fn write_unless_held(path: &Path, bytes: &[u8]) -> io::Result<()> {
    put(path, bytes, None, false)
}

/// When this fails, everything is as it was: a file that is there is written
/// over in place and never emptied first, and only one that was made here goes
/// away again. (In place, not beside it and then moved: so it keeps its
/// attributes and its other names, and whoever reads it may go on.)
fn put(path: &Path, bytes: &[u8], seen: Option<Option<&[u8]>>, judged: bool) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A command in the background may be kept from it (`rules::net`).
    let _open = judged.then(|| crate::rules::let_go(path));
    patient(|| match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(mut file) => over(&mut file, bytes, seen),
        Err(e) if e.kind() == io::ErrorKind::NotFound => anew(path, bytes),
        Err(e) => Err(e),
    })
}

/// Puts `bytes` in the place of all that the file holds.
fn over(file: &mut fs::File, bytes: &[u8], seen: Option<Option<&[u8]>>) -> io::Result<()> {
    let mut old = Vec::new();
    file.read_to_end(&mut old)?;
    if seen.is_some_and(|s| s != Some(old.as_slice())) {
        return Err(changed());
    }
    let time = file.metadata().and_then(|m| m.modified()).ok();
    let len = bytes.len() as u64;
    let mut lay = || -> io::Result<()> {
        // Room for more comes first: a full disk says so while nothing is lost.
        if bytes.len() > old.len() {
            file.set_len(len)?;
        }
        // Then what will be cut off, as it is: only a write asks whether
        // somebody holds that part, and nothing is changed yet.
        file.seek(io::SeekFrom::Start(len))?;
        file.write_all(old.get(bytes.len()..).unwrap_or_default())?;
        file.rewind()?;
        file.write_all(bytes)?;
        file.set_len(len)
    };
    let done = lay();
    if done.is_err() {
        lay_back(file, &old, time);
    }
    done
}

/// The file as it was before a write that failed. Piece by piece: a part that
/// somebody holds cannot be written, but then the new text is not in it either.
fn lay_back(file: &mut fs::File, old: &[u8], time: Option<SystemTime>) {
    const PIECE: usize = 1 << 16;
    let _ = file.set_len(old.len() as u64);
    for (n, piece) in old.chunks(PIECE).enumerate() {
        let _ = file.seek(io::SeekFrom::Start((n * PIECE) as u64)).and_then(|_| file.write_all(piece));
    }
    if let Some(t) = time {
        let _ = file.set_modified(t);
    }
}

/// Makes a file, or leaves none.
fn anew(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // (A link to a file that is not there: that one is made.)
    let to = fs::read_link(path).ok().map(|to| path.parent().unwrap_or(path).join(to));
    let path = to.as_deref().unwrap_or(path);
    let made = fs::OpenOptions::new().write(true).create_new(true).open(path);
    let mut file = made.map_err(|e| if e.kind() == io::ErrorKind::AlreadyExists { changed() } else { e })?;
    let done = file.write_all(bytes);
    drop(file);
    if done.is_err() {
        let _ = patient(|| fs::remove_file(path));
    }
    done
}

/// Somebody else was at the file after the caller had looked.
fn changed() -> io::Error {
    io::Error::other("another program has changed it at this very moment")
}

pub fn remove(path: &Path) -> io::Result<()> {
    let _open = crate::rules::let_go(path);
    fs::remove_file(path)
}

/// Takes back a write that went well, because another one that belongs to it
/// did not: the file with these bytes again, or gone, when it was made then.
pub fn put_back(path: &Path, before: Option<&[u8]>) {
    let _ = match before {
        Some(b) => write(path, b),
        None => remove(path),
    };
}

/// What to say when a file cannot be written.
pub fn explain(e: &io::Error) -> String {
    if busy(e) {
        "another program has the file open (close it there, then try again)".into()
    } else if e.kind() == io::ErrorKind::PermissionDenied {
        "access denied (read-only file, or a folder that needs administrator rights)".into()
    } else {
        e.to_string()
    }
}

/// The same for the user.
pub fn explain_to_user(e: &io::Error) -> String {
    if busy(e) {
        say!("another program has the file open; close it there and try again", "một chương trình khác đang mở file; hãy đóng file ở đó rồi thử lại")
    } else if e.kind() == io::ErrorKind::PermissionDenied {
        say!("access denied (a read-only file, or a folder that needs administrator rights)", "Windows không cho phép (file chỉ đọc, hoặc thư mục cần quyền quản trị)")
    } else {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log cut inside a letter, a row from an old program: the rest is read
    /// as it is, and every byte goes back.
    #[test]
    fn one_broken_byte_is_one_broken_byte() {
        let whole = "Dòng 1: khách hàng Nguyễn Thị Ánh\r\nDòng 2: khách hàng Trần Văn Bình đặt hai áo\r\n";
        for cut in [b"caf\xE9 s\xFFa\n".as_slice(), "Dòng 3: á".as_bytes().split_last().unwrap().1] {
            let bytes = [whole.as_bytes(), cut].concat();
            let (text, enc) = decode(&bytes).unwrap();
            assert_eq!(enc, Encoding::Broken);
            assert!(text.starts_with(whole));
            assert_eq!(encode(&text, enc).unwrap(), bytes);
            assert!(readable(text.clone()).contains('\u{fffd}') && !readable(text).contains(is_broken));
        }
        // An old code page is still read as one.
        assert_eq!(decode(b"caf\xE9 cr\xE8me br\xFBl\xE9e").unwrap().1, Encoding::Bytes);
        // Written by somebody who saw `�`, the bytes stay what they were.
        let (text, _) = decode(&[whole.as_bytes(), b"gi\xE1: 5\xA0000\nB\xE0n\n"].concat()).unwrap();
        let at = |gone: &str, new: &str| {
            let from = text.find(gone).unwrap();
            assert!(readable(text.clone())[broken_at(&text)[0]..].starts_with(GONE));
            encode(&restored_at(&text, &text[from..], new), Encoding::Broken).unwrap()
        };
        assert_eq!(at("gi", "gi\u{fffd}: 6\u{fffd}000\nB\u{fffd}n\n"), b"gi\xE1: 6\xA0000\nB\xE0n\n");
        // In another order, and beside a line that has gone.
        assert_eq!(at("gi", "B\u{fffd}n\r\ngi\u{fffd}: 5\u{fffd}000"), b"B\xE0n\r\ngi\xE1: 5\xA0000");
        assert_eq!(at("gi", "(B\u{fffd}n)"), b"(B\xE0n)");
        assert_eq!(restored("a", "b\u{fffd}"), "b\u{fffd}");
    }

    /// Two that are shown alike are each what they were as long as both are there;
    /// of one alone nobody knows which it is, and it is said.
    #[test]
    fn broken_bytes_that_look_alike_are_not_mixed_up() {
        let (old, enc) = decode(&["Tên hàng;Đơn giá\n".as_bytes(), b"B\xE1n;1\nB\xE0n;1\ngi\xE1;2\n"].concat()).unwrap();
        let cases: [(&str, &[u8], usize); 4] = [
            ("gi\u{fffd};2\nB\u{fffd}n;1\nB\u{fffd}n;1\n", b"gi\xE1;2\nB\xE1n;1\nB\xE0n;1\n", 0),
            ("B\u{fffd}n;1\ngi\u{fffd};3\n", b"B\xEF\xBF\xBDn;1\ngi\xE1;3\n", 1),
            ("m\u{fffd}i\n", b"m\xEF\xBF\xBDi\n", 1),
            ("none\n", b"none\n", 0),
        ];
        for (sent, want, left) in cases {
            let new = restored(&old, sent);
            assert_eq!(encode(&new, enc).unwrap(), want, "{sent}");
            assert_eq!(signs_note(&old, &new).map_or(0, |n| n.split(' ').next().unwrap().parse::<usize>().unwrap()), left, "{sent}");
        }
        // In the place of a part: a line that comes in is one of the whole file, then one
        // with a word of its neighbour; a changed one keeps its byte, whatever it looks
        // like now. Which of two lines that differ it is nobody knows.
        let (was, _) = decode(&["Tên hàng;Đơn giá\n".as_bytes(), b"B\xE1n;10\nB\xE8n;10\nB\xE0n;7\nB\xE1n;4\n"].concat()).unwrap();
        let cases: [(usize, &str, &[u8]); 8] = [
            (1, "B\u{fffd}n;7\nB\u{fffd}n;4", b"B\xE0n;7\nB\xE1n;4"),
            (1, "B\u{fffd}n;7\r\nB\u{fffd}n con;5", b"B\xE0n;7\r\nB\xE0n con;5"),
            (1, "B\u{fffd}n;4", b"B\xE0n;4"),
            (1, "B\u{fffd}ng;8", b"B\xE0ng;8"),
            (1, "B\u{fffd}n;7\nB\u{fffd}n;10", b"B\xE0n;7\nB\xEF\xBF\xBDn;10"),
            // Two rows: other prices, one of them as the other row had it; one other price
            // for two that look the same; the two in the other order.
            (2, "B\u{fffd}n;7\nB\u{fffd}n;8", b"B\xE8n;7\nB\xE0n;8"),
            (3, "B\u{fffd}n;10\nB\u{fffd}n;4\nB\u{fffd}n;7", b"B\xE1n;10\nB\xE8n;4\nB\xE0n;7"),
            (2, "B\u{fffd}n;7\nB\u{fffd}n;10", b"B\xE0n;7\nB\xE8n;10"),
        ];
        for (rows, sent, want) in cases {
            let gone = was.lines().take(4).skip(4 - rows).collect::<Vec<_>>().join("\n");
            assert_eq!(encode(&restored_at(&was, &gone, sent), enc).unwrap(), want, "{sent}");
        }
        // Two copies beside them say no more than one.
        let new = restored(&old, &format!("{old}B\u{fffd}n;1\nB\u{fffd}n;1\n"));
        assert!(signs_note(&old, &new).unwrap().starts_with("2 "), "{new}");
        // A file without broken bytes: whoever writes the sign means it.
        assert_eq!(signs_note("a", "\u{fffd}"), None);
    }

    #[test]
    fn encodings_survive_a_round_trip() {
        for (bytes, want) in [
            (b"\xEF\xBB\xBFch\xC3\xA0o".to_vec(), Encoding::Utf8Bom),
            ("chào".as_bytes().to_vec(), Encoding::Utf8),
            (encode("chào", Encoding::Utf16Le).unwrap(), Encoding::Utf16Le),
            (encode("chào", Encoding::Utf16Be).unwrap(), Encoding::Utf16Be),
            (b"caf\xE9 \x93x\x94".to_vec(), Encoding::Bytes),
        ] {
            let (text, enc) = decode(&bytes).unwrap();
            assert_eq!(enc, want);
            assert_eq!(encode(&text, enc).unwrap(), bytes);
        }
        assert!(encode("tiếng Việt", Encoding::Bytes).unwrap_err().contains("UTF-8"));
        assert_eq!(decode(b"\x00\x01"), Err("binary"));
    }

    fn tmp() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("punibot-half-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Another program holds the file: some let others read it meanwhile, some
    /// do not. Emptied first, it would be lost.
    #[cfg(windows)]
    #[test]
    fn a_failed_write_leaves_the_file_as_it_was() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::LockFileEx;
        use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};
        let dir = tmp();
        let p = dir.join("so.txt");
        // (More than one piece, see `lay_back`.)
        let old = "khách hàng 1\n".repeat(8_000);
        fs::write(&p, &old).unwrap();
        let open = || fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
        let was = fs::metadata(&p).unwrap().modified().unwrap();
        let as_it_was = |what: &str| {
            assert!(fs::read_to_string(&p).unwrap() == old, "{what}");
            assert_eq!(fs::metadata(&p).unwrap().modified().unwrap(), was, "{what}");
        };
        for alone in [false, true] {
            let held = fs::File::open(&p).unwrap();
            let got = if alone { held.lock() } else { held.lock_shared() };
            got.unwrap();
            for new in ["ngắn\n".to_string(), old.replace('1', "2"), old.repeat(2), String::new()] {
                assert!(busy(&over(&mut open(), new.as_bytes(), None).unwrap_err()));
            }
            let e = write_whole(&p, b"x", Some(old.as_bytes())).unwrap_err();
            assert!(explain(&e).contains("another program has the file open"), "{e}");
            drop(held);
            as_it_was("held");
        }
        // Only some of it, behind the end of the new text.
        let held = fs::File::open(&p).unwrap();
        let mut part = OVERLAPPED { Anonymous: OVERLAPPED_0 { Anonymous: OVERLAPPED_0_0 { Offset: 100, OffsetHigh: 0 } }, ..Default::default() };
        assert_ne!(unsafe { LockFileEx(held.as_raw_handle(), 0, 0, 5, 0, &mut part) }, 0);
        for new in ["ngắn\n", ""] {
            assert!(busy(&over(&mut open(), new.as_bytes(), None).unwrap_err()));
        }
        drop(held);
        as_it_was("held in part");
        // The disk is full after a few bytes.
        let mut file = open();
        file.write_all("dở dang".repeat(9_500).as_bytes()).unwrap();
        lay_back(&mut file, old.as_bytes(), Some(was));
        drop(file);
        as_it_was("half");
        // And with nobody in the way it is written, longer and shorter.
        for new in [old.repeat(2), "ngắn\n".to_string(), String::new()] {
            write(&p, new.as_bytes()).unwrap();
            assert!(fs::read_to_string(&p).unwrap() == new);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_file_that_is_not_there_is_new() {
        let dir = tmp();
        let p = dir.join("a.txt");
        assert_eq!(read_if_there(&p).unwrap(), None);
        assert_eq!(read_if_there(&dir.join("no/such/folder.txt")).unwrap(), None);
        // (A folder cannot be read as a file, but it is there.)
        assert!(read_if_there(&dir).is_err());
        write_whole(&dir.join("deep/er/b.txt"), b"b", None).unwrap();
        // It has come to be, or changed, since the caller looked.
        fs::write(&p, "theirs").unwrap();
        for before in [None, Some(b"mine".as_slice())] {
            let e = write_whole(&p, b"x", before).unwrap_err();
            assert!(explain(&e).contains("changed it at this very moment"), "{e}");
            assert!(anew(&p, b"x").is_err());
            assert_eq!(read_if_there(&p).unwrap().unwrap(), b"theirs");
        }
        write_whole(&p, b"mine", Some(b"theirs")).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"mine");
        // Taken back: what it held, or gone again.
        put_back(&p, Some(b"theirs"));
        put_back(&dir.join("deep/er/b.txt"), None);
        assert_eq!(fs::read(&p).unwrap(), b"theirs");
        assert!(!dir.join("deep/er/b.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Its other names, that it is hidden, and somebody who reads it.
    #[cfg(windows)]
    #[test]
    fn a_file_that_is_written_over_stays_the_same_file() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const HIDDEN: u32 = 2;
        let dir = tmp();
        let (p, other) = (dir.join("a.txt"), dir.join("b.txt"));
        fs::OpenOptions::new().write(true).create_new(true).attributes(HIDDEN).open(&p).unwrap().write_all(b"one").unwrap();
        fs::hard_link(&p, &other).unwrap();
        let mut reader = fs::File::open(&p).unwrap();
        write_whole(&p, b"one and two", Some(b"one")).unwrap();
        assert_eq!(fs::read(&other).unwrap(), b"one and two");
        assert_eq!(fs::metadata(&p).unwrap().file_attributes() & HIDDEN, HIDDEN);
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "one and two");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_windows_scripts() {
        let scope = WorkspaceScope::new(&std::env::temp_dir().join("punibot-no-such-folder").to_string_lossy(), true);
        assert_eq!(encoding_for_new(Path::new("a.ps1"), "Write-Host 'Chào'", &scope), Encoding::Utf8Bom);
        assert_eq!(encoding_for_new(Path::new("a.ps1"), "Write-Host 'Hi'", &scope), Encoding::Utf8);
        assert_eq!(encoding_for_new(Path::new("a.py"), "print('Chào')", &scope), Encoding::Utf8);
        for (name, old, enc, new, want) in [
            ("a.ps1", "x", Encoding::Utf8, "Chào", Encoding::Utf8Bom),
            ("a.vbs", "x", Encoding::Utf8, "Chào", Encoding::Utf16Le),
            ("a.ps1", "x", Encoding::Utf8, "y", Encoding::Utf8),
            ("a.ps1", "Chào", Encoding::Utf8, "Chào bạn", Encoding::Utf8),
            ("a.ps1", "caf\u{e9}", Encoding::Bytes, "caf\u{e9}s", Encoding::Bytes),
            ("a.py", "x", Encoding::Utf8, "Chào", Encoding::Utf8),
        ] {
            assert_eq!(encoding_after(Path::new(name), old, enc, new, &scope), want, "{name}: {old} -> {new}");
        }
        assert_eq!(breaks_for_new(Path::new("a.BAT"), "@echo off\n:x\n"), "@echo off\r\n:x\r\n");
        assert_eq!(breaks_for_new(Path::new("a.sh"), "x\n"), "x\n");
    }
}
