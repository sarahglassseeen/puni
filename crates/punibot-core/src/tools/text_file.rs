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
    /// Not valid UTF-8: every byte became one character and goes back as it was.
    Bytes,
}

/// Decodes file bytes; binary data is refused.
pub fn decode(bytes: &[u8]) -> Result<(String, Encoding), &'static str> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(rest.to_vec()).map(|t| (t, Encoding::Utf8Bom)).map_err(|_| "invalid UTF-8 after BOM");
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
    patient(|| fs::write(path, bytes))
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
    fn new_windows_scripts() {
        assert_eq!(encoding_for_new(Path::new("a.ps1"), "Write-Host 'Chào'"), Encoding::Utf8Bom);
        assert_eq!(encoding_for_new(Path::new("a.ps1"), "Write-Host 'Hi'"), Encoding::Utf8);
        assert_eq!(encoding_for_new(Path::new("a.py"), "print('Chào')"), Encoding::Utf8);
        assert_eq!(breaks_for_new(Path::new("a.BAT"), "@echo off\n:x\n"), "@echo off\r\n:x\r\n");
        assert_eq!(breaks_for_new(Path::new("a.sh"), "x\n"), "x\n");
    }
}
