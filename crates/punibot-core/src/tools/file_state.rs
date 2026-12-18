//! What each conversation knows about the files on disk.
//!
//! Two things are kept per reader (a chat, or one subagent of it):
//! - which text it was shown already, so reading an unchanged range again
//!   costs one line. Only while that text is still in its context: after a
//!   compaction [`context_cut`] forgets it;
//! - the state of every file it read or wrote, so a whole file is never
//!   overwritten unseen, nor over changes made since. What the agent's own
//!   commands change (a formatter, a generator) counts as its own work
//!   ([`before_command`], [`adopt`]); what others changed is told once at the
//!   start of a turn ([`changed_elsewhere`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// Size and time of a file: a cheap sign that it is still the same.
type Meta = (u64, SystemTime);

fn meta_of(path: &Path) -> Option<Meta> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

struct Seen {
    path: PathBuf,
    hash: u64,
    meta: Option<Meta>,
}

#[derive(Default)]
struct Reader {
    /// path → the content last read or written.
    files: HashMap<String, Seen>,
    /// path|range → hash of the file when the range was shown.
    shown: HashMap<String, u64>,
    /// For dropping the reader that was quiet longest.
    used: u64,
}

#[derive(Default)]
struct Readers {
    map: HashMap<String, Reader>,
    clock: u64,
}

static READERS: Mutex<Option<Readers>> = Mutex::new(None);
const MAX_READERS: usize = 64;
const MAX_FILES: usize = 4_000;

fn with<R>(reader: &str, f: impl FnOnce(&mut Reader) -> R) -> R {
    let mut g = READERS.lock().unwrap_or_else(|p| p.into_inner());
    let all = g.get_or_insert_with(Readers::default);
    all.clock += 1;
    let now = all.clock;
    if !all.map.contains_key(reader) && all.map.len() >= MAX_READERS {
        if let Some(oldest) = all.map.iter().min_by_key(|(_, r)| r.used).map(|(k, _)| k.clone()) {
            all.map.remove(&oldest);
        }
    }
    let r = all.map.entry(reader.to_string()).or_default();
    r.used = now;
    if r.files.len() > MAX_FILES {
        r.files.clear();
        r.shown.clear();
    }
    f(r)
}

pub fn hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn key(path: &Path) -> String {
    crate::workspaces::clean_win_path(path).to_lowercase()
}

/// The reader was shown `range` of the file and the file has not changed since.
pub fn already_shown(reader: &str, path: &Path, range: &str, content: u64) -> bool {
    with(reader, |r| r.shown.get(&format!("{}|{range}", key(path))) == Some(&content))
}

/// Another text (an opened skill) that the reader may have in its context
/// already. Said once: whoever asks again did not find it there and gets it.
pub fn shown_before(reader: &str, what: &str, text: &str) -> bool {
    let h = hash(text.as_bytes());
    with(reader, |r| {
        if r.shown.get(what) == Some(&h) {
            r.shown.remove(what);
            return true;
        }
        r.shown.insert(what.to_string(), h);
        false
    })
}

/// Whether the reader has this text in its context; from now on it has.
pub fn told_before(reader: &str, what: &str, text: &str) -> bool {
    let h = hash(text.as_bytes());
    with(reader, |r| r.shown.insert(what.to_string(), h) == Some(h))
}

fn seen(path: &Path, hash: u64) -> Seen {
    Seen { path: PathBuf::from(crate::workspaces::clean_win_path(path)), hash, meta: meta_of(path) }
}

pub fn was_read(reader: &str, path: &Path, range: &str, content: u64) {
    let s = seen(path, content);
    with(reader, |r| {
        r.files.insert(key(path), s);
        r.shown.insert(format!("{}|{range}", key(path)), content);
    });
}

/// The reader changed the file itself: it knows the new content.
pub fn was_written(reader: &str, path: &Path, content: u64) {
    let s = seen(path, content);
    with(reader, |r| {
        r.files.insert(key(path), s);
    });
}

/// The known files that are unchanged right before a command runs.
#[derive(Default)]
pub struct Snapshot(Vec<(String, PathBuf, Meta)>);

pub fn before_command(reader: &str) -> Snapshot {
    let known: Vec<(String, PathBuf, Meta)> = with(reader, |r| r.files.iter().filter_map(|(k, s)| Some((k.clone(), s.path.clone(), s.meta?))).collect());
    // A file that was stale before stays stale: a command does not launder
    // what somebody else changed.
    Snapshot(known.into_iter().filter(|(_, p, m)| meta_of(p) == Some(*m)).collect())
}

/// Takes over what a command changed since `before`; returns those files.
pub fn adopt(reader: &str, before: &Snapshot) -> Vec<PathBuf> {
    let mut changed = Vec::new();
    for (k, path, old) in &before.0 {
        let now = meta_of(path);
        if now == Some(*old) {
            continue;
        }
        match now.and_then(|_| std::fs::read(path).ok()) {
            Some(bytes) => {
                let h = hash(&bytes);
                let same = with(reader, |r| {
                    let was = r.files.get(k).map(|s| s.hash);
                    r.files.insert(k.clone(), Seen { path: path.clone(), hash: h, meta: now });
                    was == Some(h)
                });
                if !same {
                    changed.push(path.clone());
                }
            }
            // Deleted: nothing left to protect.
            None => with(reader, |r| {
                r.files.remove(k);
            }),
        }
    }
    changed.sort();
    changed
}

/// Known files that somebody else changed (or deleted) since the reader saw
/// them. Each change is reported once; the file stays "not current" until it
/// is read again.
pub fn changed_elsewhere(reader: &str) -> Vec<PathBuf> {
    let known: Vec<(String, PathBuf, u64, Option<Meta>)> = with(reader, |r| r.files.iter().map(|(k, s)| (k.clone(), s.path.clone(), s.hash, s.meta)).collect());
    let mut out = Vec::new();
    for (k, path, old, meta) in known {
        let now = meta_of(&path);
        if now == meta || (now.is_none() && path.exists()) {
            continue;
        }
        let same = std::fs::read(&path).is_ok_and(|b| hash(&b) == old);
        with(reader, |r| {
            if let Some(s) = r.files.get_mut(&k) {
                s.meta = now;
            }
        });
        if !same {
            out.push(path);
        }
    }
    out.sort();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    Never,
    /// Read or written by this reader and unchanged since.
    Current,
    /// Changed on disk since then.
    Stale,
}

pub fn known(reader: &str, path: &Path, content: u64) -> Known {
    with(reader, |r| match r.files.get(&key(path)) {
        None => Known::Never,
        Some(s) if s.hash == content => Known::Current,
        Some(_) => Known::Stale,
    })
}

/// Older messages left the reader's context: what it was shown may be gone.
pub fn context_cut(reader: &str) {
    with(reader, |r| r.shown.clear());
}

/// A new turn begins. Instructions for single folders (`rules:…`, see
/// [`crate::coding::nested`]) are part of the turn they were told in, not of
/// the history, so they have to be told again.
pub fn new_turn(reader: &str) {
    with(reader, |r| r.shown.retain(|what, _| !what.starts_with("rules:")));
}

/// The conversation started over (or is gone).
pub fn forget(reader: &str) {
    if let Some(all) = READERS.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        all.map.remove(reader);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_do_not_share_what_they_saw() {
        let (a, b) = (format!("a-{}", uuid::Uuid::new_v4()), format!("b-{}", uuid::Uuid::new_v4()));
        let p = Path::new(r"C:\x\File.txt");
        was_read(&a, p, "1|2000", 7);
        assert!(already_shown(&a, Path::new(r"c:\X\file.txt"), "1|2000", 7));
        assert!(!already_shown(&a, p, "1|2000", 8), "the file changed");
        assert!(!already_shown(&b, p, "1|2000", 7), "another chat never saw it");
        assert_eq!((known(&a, p, 7), known(&a, p, 8), known(&b, p, 7)), (Known::Current, Known::Stale, Known::Never));
        // A turn's own notes end with it, what is in the history does not.
        assert!(!told_before(&a, "rules:web/AGENTS.md", "use tabs") && told_before(&a, "rules:web/AGENTS.md", "use tabs"));
        new_turn(&a);
        assert!(!told_before(&a, "rules:web/AGENTS.md", "use tabs") && already_shown(&a, p, "1|2000", 7));
        context_cut(&a);
        assert!(!already_shown(&a, p, "1|2000", 7));
        assert_eq!(known(&a, p, 7), Known::Current, "it still knows the file");
        was_written(&a, p, 9);
        assert_eq!(known(&a, p, 9), Known::Current);
        forget(&a);
        assert_eq!(known(&a, p, 9), Known::Never);
    }

    #[test]
    fn own_commands_and_other_peoples_changes() {
        let dir = std::env::temp_dir().join(format!("punibot-state-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = format!("r-{}", uuid::Uuid::new_v4());
        let (a, b, c) = (dir.join("a.rs"), dir.join("b.rs"), dir.join("c.rs"));
        for p in [&a, &b, &c] {
            std::fs::write(p, "one").unwrap();
            was_read(&me, p, "1|2000", hash(b"one"));
        }
        // b changes before the command runs: not the command's doing.
        std::fs::write(&b, "two!").unwrap();
        let before = before_command(&me);
        std::fs::write(&a, "formatted").unwrap();
        std::fs::write(&b, "three").unwrap();
        std::fs::remove_file(&c).unwrap();
        assert_eq!(adopt(&me, &before), [a.clone()]);
        assert_eq!(known(&me, &a, hash(b"formatted")), Known::Current);
        assert_eq!(known(&me, &b, hash(b"three")), Known::Stale);
        assert_eq!(changed_elsewhere(&me), [b.clone()]);
        assert!(changed_elsewhere(&me).is_empty(), "said once");
        assert_eq!(known(&me, &b, hash(b"three")), Known::Stale, "but not forgotten");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
