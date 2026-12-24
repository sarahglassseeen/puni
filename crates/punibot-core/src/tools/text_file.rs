//! Text files as they are on disk: their encoding survives an edit, new files
//! get the one Windows programs expect, and a file another program holds for a
//! moment (virus scanner, editor) is tried again.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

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

/// `old` and `new` as they were written by somebody who saw `�`: with the
/// broken bytes of `hay` in those places.
pub fn restored(hay: &str, old: &str, new: &str) -> (String, String) {
    if !old.contains(GONE) || !hay.contains(is_broken) {
        return (old.to_string(), new.to_string());
    }
    let lines: Vec<(&str, String)> = hay.lines().filter(|l| l.contains(is_broken)).map(|l| (l, readable(l.to_string()))).collect();
    let line = |l: &str| -> String {
        let (body, end) = l.strip_suffix('\r').map_or((l, ""), |b| (b, "\r"));
        let found = lines.iter().filter(|_| body.contains(GONE)).find_map(|(raw, seen)| {
            let skip = seen[..seen.find(body)?].chars().count();
            Some(raw.chars().skip(skip).take(body.chars().count()).collect::<String>())
        });
        found.map_or_else(|| l.to_string(), |f| f + end)
    };
    let back = |t: &str| t.split('\n').map(line).collect::<Vec<_>>().join("\n");
    let (old, new) = (back(old), back(new));
    // A line that is changed: its broken bytes are those of the old text, in
    // their order.
    let kept: Vec<char> = old.chars().filter(|c| is_broken(*c)).collect();
    let place = |c: char| c == GONE || is_broken(c);
    if new.chars().filter(|c| place(*c)).count() != kept.len() {
        return (old, new);
    }
    let mut next = kept.into_iter();
    let new = new.chars().map(|c| if place(c) { next.next().unwrap_or(c) } else { c }).collect();
    (old, new)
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

/// Encoding for a file that does not exist yet. Windows PowerShell 5.1 reads
/// scripts without a byte order mark as ANSI, and the script host knows no
/// UTF-8 at all: accents would come out broken.
pub fn encoding_for_new(path: &Path, text: &str) -> Encoding {
    if text.is_ascii() {
        return Encoding::Utf8;
    }
    match ext(path).as_str() {
        "ps1" | "psm1" | "psd1" => Encoding::Utf8Bom,
        "vbs" => Encoding::Utf16Le,
        _ => Encoding::Utf8,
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

pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A command in the background may be kept from it (`rules::net`).
    let _open = crate::rules::let_go(path);
    patient(|| fs::write(path, bytes))
}

pub fn remove(path: &Path) -> io::Result<()> {
    let _open = crate::rules::let_go(path);
    fs::remove_file(path)
}

/// [`write`] that leaves no half file: when it fails in the middle (a full
/// disk), what was there `before` is put back.
pub fn write_whole(path: &Path, bytes: &[u8], before: Option<&[u8]>) -> io::Result<()> {
    or_put_back(path, before, || write(path, bytes))
}

fn or_put_back(path: &Path, before: Option<&[u8]>, act: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    act().inspect_err(|_| put_back(path, before))
}

/// The file as it was: with these bytes, or not there.
pub fn put_back(path: &Path, before: Option<&[u8]>) {
    let _open = crate::rules::let_go(path);
    let _ = match before {
        Some(b) if fs::read(path).is_ok_and(|now| now == b) => Ok(()),
        Some(b) => fs::write(path, b),
        None => fs::remove_file(path),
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
        let (text, enc) = decode(&[whole.as_bytes(), b"gi\xE1: 5\xA0000\n"].concat()).unwrap();
        let (old, new) = restored(&text, "gi\u{fffd}: 5\u{fffd}000", "gi\u{fffd}: 6\u{fffd}000");
        assert!(text.contains(&old));
        assert_eq!(encode(&text.replace(&old, &new), enc).unwrap(), [whole.as_bytes(), b"gi\xE1: 6\xA0000\n"].concat());
        assert_eq!(restored("a", "b", "c"), ("b".to_string(), "c".to_string()));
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

    #[test]
    fn a_failed_write_leaves_the_file_as_it_was() {
        let dir = std::env::temp_dir().join(format!("punibot-half-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join("old.txt"), dir.join("new.txt"));
        fs::write(&old, "all of it").unwrap();
        // The disk is full after a few bytes.
        let half = |p: &Path| {
            fs::write(p, "al").unwrap();
            Err(io::Error::other("no space left"))
        };
        assert!(or_put_back(&old, Some(b"all of it"), || half(&old)).is_err());
        assert!(or_put_back(&new, None, || half(&new)).is_err());
        assert_eq!(fs::read_to_string(&old).unwrap(), "all of it");
        assert!(!new.exists());
        write_whole(&new, b"x", None).unwrap();
        assert_eq!(fs::read_to_string(&new).unwrap(), "x");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_windows_scripts() {
        assert_eq!(encoding_for_new(Path::new("a.ps1"), "Write-Host 'Chào'"), Encoding::Utf8Bom);
        assert_eq!(encoding_for_new(Path::new("a.ps1"), "Write-Host 'Hi'"), Encoding::Utf8);
        assert_eq!(encoding_for_new(Path::new("a.py"), "print('Chào')"), Encoding::Utf8);
        assert_eq!(breaks_for_new(Path::new("a.BAT"), "@echo off\n:x\n"), "@echo off\r\n:x\r\n");
        assert_eq!(breaks_for_new(Path::new("a.sh"), "x\n"), "x\n");
    }
}
