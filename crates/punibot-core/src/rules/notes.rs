//! Notes about the rules that stay in a conversation. A later turn sends every
//! note of the app again where it stood, so that the provider finds it in its
//! cache. One that says what the owner has changed since is left out: it would
//! stand there as an order nobody gives any more. That costs nothing, for the
//! system prompt has changed with the rules.

use std::cell::OnceCell;

use super::*;
use crate::db::StoredMessage;

/// Told when a turn is at work while the owner takes all rules back.
pub const TAKEN_BACK: &str = "The owner took back the rules that stood at the top: they do not hold any more.";

/// What the model is told while the file with the rules cannot be read.
pub(super) fn unread(why: &str) -> String {
    format!("{UNREAD} ({why}). Until the owner fixes it in Settings → Rules, nothing that changes something or sends something out can run, and replies cannot be shown. Tell the user so in one sentence.")
}

/// How the notes begin: [`Guard::note`], [`Guard::changed_note`],
/// [`Guard::note_for`], [`TAKEN_BACK`], [`unread`].
const STILL: &str = "The owner's rules still hold";
const CHANGED: &str = "The owner changed the rules";
const FILES: &str = "The owner's rules for the files";
const TAKEN: &str = "The owner took back the rules";
const UNREAD: &str = "The owner's rule file (RULES.md) could not be read";

impl Guard {
    /// What a turn at work is told when the rules are not those it knows.
    pub fn news(&self) -> String {
        match &self.broken {
            Some(e) => unread(e),
            None if self.rules.is_empty() => TAKEN_BACK.into(),
            None => self.changed_note(),
        }
    }

    /// What is told of a rule when a file it speaks about is first touched.
    pub(super) fn file_line(&self, i: usize) -> String {
        format!("- {}: {}", self.rules[i].label(i + 1), truncate_chars(&said(&self.rules[i..=i], 500).join(" "), 500))
    }

    fn about_files(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.rules.len()).filter(|i| !self.rules[*i].globs.is_empty())
    }

    /// The rules about files that a conversation holds already, by their place
    /// (for [`Guard::note_for`]).
    pub fn told_in(&self, wire: &[Value]) -> Vec<usize> {
        let told: Vec<&str> = wire.iter().filter_map(|m| m.get("content")?.as_str()?.strip_prefix("[PUNI] ")).filter(|t| t.starts_with(FILES)).flat_map(str::lines).collect();
        if told.is_empty() {
            return Vec::new();
        }
        self.about_files().filter(|i| told.contains(&self.file_line(*i).as_str())).collect()
    }
}

/// Whether this message of a request told the model that the rules are others
/// than at the top.
pub fn tells_a_change(m: &Value) -> bool {
    m.get("content").and_then(Value::as_str).and_then(|t| t.strip_prefix("[PUNI] ")).is_some_and(|t| [CHANGED, TAKEN, UNREAD].iter().any(|b| t.starts_with(b)))
}

/// Takes the notes out of a stored conversation that say something about the
/// rules that is not so any more; every other note stays as it is, byte for byte.
pub fn leave_out_old(history: &mut [StoredMessage], guard: Option<&Guard>) {
    let old = Old::new(guard);
    for u in history.iter_mut().filter_map(|m| m.unseen.as_mut()) {
        u.notes.retain(|n| !old.is(n));
    }
}

/// [`leave_out_old`] for messages of a request.
pub fn drop_old(notes: &mut Vec<Value>, guard: Option<&Guard>) {
    let old = Old::new(guard);
    notes.retain(|m| !m.get("content").and_then(Value::as_str).is_some_and(|n| old.is(n)));
}

/// What the notes would say now, worked out once and only when it is needed.
struct Old<'a> {
    guard: Option<&'a Guard>,
    still: OnceCell<String>,
    changed: OnceCell<String>,
    files: OnceCell<Vec<String>>,
}

impl<'a> Old<'a> {
    fn new(guard: Option<&'a Guard>) -> Self {
        Self { guard: guard.filter(|g| !g.rules.is_empty()), still: OnceCell::new(), changed: OnceCell::new(), files: OnceCell::new() }
    }

    fn is(&self, note: &str) -> bool {
        let Some(text) = note.strip_prefix("[PUNI] ").filter(|t| t.starts_with("The owner")) else { return false };
        let Some(g) = self.guard else { return [STILL, CHANGED, FILES, TAKEN, UNREAD].iter().any(|b| text.starts_with(b)) };
        if text.starts_with(STILL) {
            return self.still.get_or_init(|| g.note()).trim() != text;
        }
        if text.starts_with(CHANGED) {
            return self.changed.get_or_init(|| g.changed_note()).trim() != text;
        }
        if text.starts_with(FILES) {
            let now = self.files.get_or_init(|| g.about_files().map(|i| g.file_line(i)).collect());
            return text.lines().skip(1).any(|l| !now.iter().any(|n| n == l));
        }
        text.starts_with(TAKEN) || text.starts_with(UNREAD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(text: &str) -> Guard {
        Settings { rules: parse(text, "RULES.md"), ..Default::default() }.guard(true).unwrap()
    }

    fn told(text: &str) -> String {
        crate::prompt::note(text)["content"].as_str().unwrap().to_string()
    }

    const BEFORE: &str = "## Thuế\nThuế suất VAT luôn tính 8%\nGiữ giọng văn trang trọng\n\n## Rust\nĐường dẫn: *.rs\nGiữ thay đổi nhỏ gọn.\n\n## Web\nĐường dẫn: *.ts\nKhông dùng any.";

    #[test]
    fn a_note_goes_when_its_rules_are_others() {
        let g = guard(BEFORE);
        let (rs, ts) = (g.note_for(&["a.rs".into()], &[]).unwrap().1, g.note_for(&["a.ts".into(), "b.rs".into()], &[]).unwrap().1);
        // What the notes say and how they are known is written in two places.
        assert!(g.note().starts_with(STILL) && g.changed_note().starts_with(CHANGED) && rs.starts_with(FILES) && TAKEN_BACK.starts_with(TAKEN));
        let other = "The project has instructions for files you have just opened or changed.".to_string();
        let notes: Vec<String> = [g.note(), g.changed_note(), rs.clone(), ts, other.clone(), TAKEN_BACK.into(), unread("no access")].iter().map(|n| told(n)).collect();
        let left = |now: Option<&Guard>| {
            let mut h = vec![StoredMessage { role: "tool".into(), content: "x".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: 1, unseen: Some(crate::db::Unseen { notes: notes.clone(), ..Default::default() }) }];
            leave_out_old(&mut h, now);
            let mut wire: Vec<Value> = notes.iter().map(|n| json!({ "role": "user", "content": n })).collect();
            drop_old(&mut wire, now);
            let kept = h.remove(0).unseen.unwrap().notes;
            assert_eq!(wire.iter().map(|m| m["content"].as_str().unwrap()).collect::<Vec<_>>(), kept);
            kept
        };
        // The same rules: not a byte changes. That rules were taken back is
        // over as soon as the prompt says what holds.
        assert_eq!(left(Some(&g)), notes[..5]);
        // Another rate: only the rules about files say what they said.
        assert_eq!(left(Some(&guard(&BEFORE.replace("8%", "10%")))), notes[2..5]);
        // One of the two about files is gone: the note about it goes, the other stays.
        let fewer = BEFORE.split("\n\n## Web").next().unwrap();
        assert_eq!(left(Some(&guard(fewer))), [told(&rs), told(&other)]);
        // No rules at all.
        assert_eq!(left(None), [told(&other)]);
    }

    #[test]
    fn a_rule_about_files_is_known_by_its_line() {
        let g = guard(BEFORE);
        let both = g.note_for(&["a.ts".into(), "b.rs".into()], &[]).unwrap();
        let wire = vec![json!({ "role": "user", "content": "<sent>Monday</sent>\nsửa a.ts" }), json!({ "role": "user", "content": told(&both.1) })];
        assert_eq!((g.told_in(&wire), g.told_in(&wire[..1])), (both.0.clone(), vec![]));
        assert_eq!(g.note_for(&["c.rs".into()], &g.told_in(&wire)), None, "told together, asked for alone");
        assert!(guard(&BEFORE.replace("any", "var")).told_in(&wire).len() == 1, "another sentence is news");
    }
}
