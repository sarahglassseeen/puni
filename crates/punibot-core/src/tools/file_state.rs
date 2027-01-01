//! What each conversation knows about the files on disk.
//!
//! Two things are kept per reader (a chat, or one subagent of it):
//! - which text it was shown a moment ago, so reading an unchanged range again
//!   costs one line, once. Only while that text is still in its context: after
//!   a compaction [`context_cut`] forgets it;
//! - the state of every file it read or wrote and which lines of it were shown,
//!   so a whole file is never overwritten unseen, nor over changes made since.
//!   What the agent's own commands change (a formatter, a generator) counts as
//!   its own work ([`before_command`], [`adopt`]); what others changed is told
//!   once at the start of a turn ([`changed_elsewhere`]);
//! - the text of a whole-file write that was refused for that reason: to go
//!   ahead, nobody has to write it again ([`keep_refused`]).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// Size and time of a file: a cheap sign that it is still the same.
type Meta = (u64, SystemTime);

fn meta_of(path: &Path) -> Option<Meta> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// 1-based first and last lines.
type Lines = Vec<(usize, usize)>;

/// Every line of a file, however many there are.
const ALL: (usize, usize) = (1, usize::MAX);

struct Seen {
    path: PathBuf,
    hash: u64,
    meta: Option<Meta>,
    /// The lines the reader has seen or written.
    lines: Lines,
}

#[derive(Default)]
struct Reader {
    /// path → the content last read or written.
    files: HashMap<String, Seen>,
    /// path|range → hash of the file when the range was shown, and at which call.
    shown: HashMap<String, (u64, u64)>,
    /// Tool calls so far.
    calls: u64,
    /// path → a text `write_file` did not write yet, and the hash of the file
    /// it would have replaced.
    refused: HashMap<String, (String, u64)>,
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
/// "You have read this already" is only said about the last so many calls:
/// what lies further back is a long way to look for a model, too.
const RECENT_CALLS: u64 = 30;
/// Refused texts kept at a time (a whole small project in one reply, when it
/// has to wait for a command).
const MAX_REFUSED: usize = 40;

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

/// The reader makes a tool call.
pub fn call_made(reader: &str) {
    with(reader, |r| r.calls += 1);
}

/// The reader was shown `range` of the file a short while ago and the file has
/// not changed since. Said once: whoever asks again did not find it and gets it.
pub fn already_shown(reader: &str, path: &Path, range: &str, content: u64) -> bool {
    with(reader, |r| {
        let Some((hash, at)) = r.shown.remove(&format!("{}|{range}", key(path))) else { return false };
        hash == content && r.calls - at <= RECENT_CALLS
    })
}

/// What a read returned did not reach the reader (it was cut afterwards, or
/// the work was stopped): it has not seen the file.
pub fn not_shown(reader: &str, path: &Path) {
    let k = key(path);
    let ranges = format!("{k}|");
    with(reader, |r| {
        r.shown.retain(|what, _| !what.starts_with(&ranges));
        if let Some(s) = r.files.get_mut(&k) {
            s.lines.clear();
        }
    });
}

/// Another text (an opened skill) that the reader may have in its context
/// already. Said once: whoever asks again did not find it there and gets it.
pub fn shown_before(reader: &str, what: &str, text: &str) -> bool {
    let h = hash(text.as_bytes());
    with(reader, |r| {
        if r.shown.get(what).is_some_and(|s| s.0 == h) {
            r.shown.remove(what);
            return true;
        }
        r.shown.insert(what.to_string(), (h, r.calls));
        false
    })
}

fn seen(path: &Path, hash: u64, lines: Lines) -> Seen {
    Seen { path: PathBuf::from(crate::workspaces::clean_win_path(path)), hash, meta: meta_of(path), lines }
}

/// The reader was shown the whole file.
pub fn was_read(reader: &str, path: &Path, range: &str, content: u64) {
    lines_read(reader, path, range, content, vec![ALL]);
}

/// The reader was shown these lines of the file (1-based, first and last), as
/// far as they were shown in full.
pub fn lines_read(reader: &str, path: &Path, range: &str, content: u64, lines: Lines) {
    let mut s = seen(path, content, lines);
    with(reader, |r| {
        if let Some(old) = r.files.get_mut(&key(path)).filter(|old| old.hash == content) {
            s.lines.append(&mut old.lines);
        }
        r.files.insert(key(path), s);
        r.shown.insert(format!("{}|{range}", key(path)), (content, r.calls));
    });
}

/// The reader wrote the whole file: it knows the content.
pub fn was_written(reader: &str, path: &Path, content: u64) {
    let s = seen(path, content, vec![ALL]);
    with(reader, |r| {
        r.files.insert(key(path), s);
    });
}

/// Files have other names now (from, to): what was seen of them is known there, too.
/// All of them at once, for under an old name there may be another file by now.
pub fn was_moved(reader: &str, moves: &[(&Path, &Path)]) {
    let known: Vec<_> = with(reader, |r| moves.iter().filter_map(|(from, to)| r.files.get(&key(from)).map(|s| (*to, s.hash, s.lines.clone()))).collect());
    let there: Vec<(String, Seen)> = known.into_iter().map(|(to, hash, lines)| (key(to), seen(to, hash, lines))).collect();
    with(reader, |r| r.files.extend(there));
}

/// The reader has deleted the file or moved it away: that is no change somebody
/// else made ([`changed_elsewhere`]). (Something may have come in its place.)
pub fn was_removed(reader: &str, path: &Path) {
    if meta_of(path).is_none() {
        with(reader, |r| {
            r.files.remove(&key(path));
        });
    }
}

/// The reader changed parts of the file (`old` and `new`: text and hash). It
/// knows the lines it wrote and those it had seen before, not the others.
pub fn was_edited(reader: &str, path: &Path, old: (&str, u64), new: (&str, u64)) {
    let known = seen_lines(reader, path, old.1).unwrap_or_default();
    let lines = if known.contains(&ALL) {
        vec![ALL]
    } else {
        let (a, b): (Vec<&str>, Vec<&str>) = (old.0.lines().collect(), new.0.lines().collect());
        let ops = super::edit_match::line_ops(&a, &b);
        let count = |sign: char| ops.iter().filter(|(op, _)| *op == sign).count();
        // Two changes too far apart to compare what is between them: all of that
        // counts as taken out and put in again. Written is only what was not there.
        // (A text like `}` stands in many places: whoever has read one knows it.)
        let far = count('-') * count('+') > super::edit_match::MOST_PAIRS;
        let texts = |seen: bool| -> HashSet<&str> { a.iter().enumerate().filter(|(i, _)| far && covers(&known, i + 1) == seen).map(|(_, l)| *l).collect() };
        let (read, unread) = (texts(true), texts(false));
        let (mut before, mut after) = (0, 0);
        let mut out = Lines::new();
        for (op, line) in &ops {
            before += usize::from(*op != '+');
            after += usize::from(*op != '-');
            if *op == '-' || *op == ' ' && !covers(&known, before) || *op == '+' && unread.contains(line) && !read.contains(line) {
                continue;
            }
            match out.last_mut() {
                Some(l) if l.1 + 1 == after => l.1 = after,
                _ => out.push((after, after)),
            }
        }
        out
    };
    let s = seen(path, new.1, lines);
    with(reader, |r| {
        r.files.insert(key(path), s);
    });
}

/// Whether `line` is one of `lines`.
pub fn covers(lines: &[(usize, usize)], line: usize) -> bool {
    lines.iter().any(|(from, to)| (*from..=*to).contains(&line))
}

/// The lines of this content the reader has seen; `None` when it never saw the
/// file, or not since it was changed.
pub fn seen_lines(reader: &str, path: &Path, content: u64) -> Option<Vec<(usize, usize)>> {
    with(reader, |r| r.files.get(&key(path)).filter(|s| s.hash == content).map(|s| s.lines.clone()))
}

/// Keeps a text that was not written, because `disk` (the hash of the file it
/// would replace) holds something the reader has not seen.
pub fn keep_refused(reader: &str, path: &Path, text: String, disk: u64) {
    with(reader, |r| {
        if r.refused.len() >= MAX_REFUSED {
            r.refused.clear();
        }
        r.refused.insert(key(path), (text, disk));
    });
}

/// The text kept for this file, if there is one. It is given out once.
pub fn take_refused(reader: &str, path: &Path) -> Option<(String, u64)> {
    with(reader, |r| r.refused.remove(&key(path)))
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
                    let (was, lines) = r.files.remove(k).map(|s| (s.hash, s.lines)).unzip();
                    r.files.insert(k.clone(), Seen { path: path.clone(), hash: h, meta: now, lines: lines.unwrap_or_else(|| vec![ALL]) });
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

/// A new turn begins: a refused text belongs to the turn it was refused in.
/// What was shown stays known: it is kept with the history.
pub fn new_turn(reader: &str) {
    with(reader, |r| r.refused.clear());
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
        assert!(!already_shown(&b, p, "1|2000", 7), "another chat never saw it");
        assert!(already_shown(&a, Path::new(r"c:\X\file.txt"), "1|2000", 7));
        assert!(!already_shown(&a, p, "1|2000", 7), "said once");
        was_read(&a, p, "1|2000", 7);
        assert!(!already_shown(&a, p, "1|2000", 8), "the file changed");
        // Long ago: it is easier to read it again than to find it.
        was_read(&a, p, "1|2000", 7);
        (0..RECENT_CALLS).for_each(|_| call_made(&a));
        assert!(already_shown(&a, p, "1|2000", 7));
        was_read(&a, p, "1|2000", 7);
        (0..=RECENT_CALLS).for_each(|_| call_made(&a));
        assert!(!already_shown(&a, p, "1|2000", 7));
        was_read(&a, p, "1|2000", 7);
        assert_eq!((known(&a, p, 7), known(&a, p, 8), known(&b, p, 7)), (Known::Current, Known::Stale, Known::Never));
        // What was shown is in the history, so the next turn knows it too.
        new_turn(&a);
        assert!(already_shown(&a, p, "1|2000", 7));
        was_read(&a, p, "1|2000", 7);
        context_cut(&a);
        assert!(!already_shown(&a, p, "1|2000", 7));
        assert_eq!(known(&a, p, 7), Known::Current, "it still knows the file");
        was_written(&a, p, 9);
        assert_eq!(known(&a, p, 9), Known::Current);
        forget(&a);
        assert_eq!(known(&a, p, 9), Known::Never);
    }

    #[test]
    fn only_lines_that_were_shown_are_known() {
        let me = format!("l-{}", uuid::Uuid::new_v4());
        let p = Path::new(r"C:\x\Long.txt");
        let old: String = (1..=20).map(|i| format!("{i}\n")).collect();
        lines_read(&me, p, "1|5", 1, vec![(1, 5)]);
        lines_read(&me, p, "9|2", 1, vec![(9, 10)]);
        let lines = seen_lines(&me, p, 1).unwrap();
        assert!([1, 5, 9, 10].iter().all(|l| covers(&lines, *l)) && ![6, 8, 11].iter().any(|l| covers(&lines, *l)));
        assert_eq!(seen_lines(&me, p, 2), None, "other content");
        // An edit moves them along and adds what it wrote.
        let new = old.replacen("3\n", "3\na\nb\n", 1).replacen("15\n", "fifteen\n", 1);
        was_edited(&me, p, (&old, 1), (&new, 2));
        assert_eq!(seen_lines(&me, p, 2).unwrap(), [(1, 7), (11, 12), (17, 17)]);
        // Read, but cut before it arrived.
        lines_read(&me, p, "1|2000", 3, vec![ALL]);
        not_shown(&me, p);
        assert!(!already_shown(&me, p, "1|2000", 3) && seen_lines(&me, p, 3).unwrap().is_empty());
        assert_eq!(known(&me, p, 3), Known::Current, "changes from outside are still noticed");
        was_written(&me, p, 4);
        assert_eq!(seen_lines(&me, p, 4).unwrap(), [ALL]);
        // A refused text is there once, and only in its turn.
        keep_refused(&me, p, "text".into(), 4);
        assert_eq!(take_refused(&me, p), Some(("text".into(), 4)));
        keep_refused(&me, p, "text".into(), 4);
        new_turn(&me);
        assert_eq!(take_refused(&me, p), None);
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
