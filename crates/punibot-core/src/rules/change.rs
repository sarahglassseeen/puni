//! Rules that change while PUNI is at work.
//!
//! Nothing in a chat lifts a rule. While a command runs, the files the rules
//! stand in are held (`locks`); but the owner may edit them in Notepad at any
//! time, and a command that goes on in the background is not kept from them
//! any more. So what a new text adds counts at once, and what it leaves out
//! goes on holding: until the turn is over, and where a command of the agent
//! ran unattended, until the owner has saved the rules in Settings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use super::*;

/// A file with rules as it was read well the last time.
#[derive(Clone)]
struct Last {
    text: String,
    rules: Vec<Rule>,
    at: SystemTime,
    /// The file was in doubt when PUNI was closed, see [`held_text`].
    open: bool,
}

impl Last {
    /// Whether a command nobody waits for may have changed the file since.
    fn is_doubtful(&self, path: &Path) -> bool {
        // (Windows' own time of the change: not the one a program can set.)
        let changed = locks::changed_at(path).filter(|t| *t > self.at).unwrap_or(self.at);
        self.open && changed == self.at || net::unattended_since(changed)
    }
}

static LAST: Mutex<Option<HashMap<PathBuf, Last>>> = Mutex::new(None);

fn last(path: &Path) -> Option<Last> {
    let known = LAST.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(path).cloned());
    known.or_else(|| if path == global_file() { from_before(&held_text()) } else { None })
}

fn remember(path: &Path, text: String, rules: Vec<Rule>) {
    LAST.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(Default::default).insert(path.to_path_buf(), Last { text, rules, at: SystemTime::now(), open: false });
}

/// Where the text stands whose rules go on holding while the owner's file is in
/// doubt: they do so after a restart, too.
pub(super) fn held_text() -> PathBuf {
    crate::config::data_dir().join("rules-held.md")
}

fn from_before(held: &Path) -> Option<Last> {
    let text = std::fs::read_to_string(held).ok()?;
    Some(Last { rules: parse(&text, "RULES.md"), at: locks::changed_at(held)?, text, open: true })
}

fn hold_on(path: &Path, text: &str) {
    let held = held_text();
    if path == global_file() && std::fs::read_to_string(&held).ok().as_deref() != Some(text) {
        let _open = let_go(&held);
        let _ = std::fs::write(&held, text);
    }
}

/// The file is not in doubt any more: the owner saved it, or it lacks nothing.
pub(super) fn settled(path: &Path) {
    let held = held_text();
    if path == global_file() && held.exists() {
        let _open = let_go(&held);
        let _ = std::fs::remove_file(&held);
    }
}

/// Asked every few seconds while something of the agent's runs unattended:
/// PUNI may be closed before a message has the owner's file read again.
pub(super) fn look() {
    let path = global_file();
    if !held_text().exists() && last(&path).is_some_and(|l| locks::changed_at(&path).is_none_or(|t| t > l.at)) {
        let _ = read_steady(&path);
    }
}

/// The text the rules of a file that counts come from.
pub(super) fn last_text(path: &Path) -> Option<String> {
    last(path).map(|l| l.text)
}

/// How the owner's file was read.
pub(super) enum Steady {
    Read(Vec<Rule>),
    /// It cannot be read now; the last good reading stands.
    Kept(Vec<Rule>, String),
    /// It leaves out rules, and a command of the agent may have done that:
    /// what it adds counts, what it leaves out goes on holding.
    Doubted(Vec<Rule>),
    /// It cannot be read and no good reading is known.
    Unreadable(String),
}

/// The rules of a file, never lost to one that cannot be read for a moment (an
/// editor that writes in place, a lock) or was saved in another encoding: the
/// last good reading stands, and with none a turn runs as if nothing were
/// allowed rather than as if there were no rules.
pub(super) fn read_steady(path: &Path) -> Steady {
    let read = || {
        read_rule_file(path).map(|t| {
            let text = t.map(|raw| clean_hidden(&raw).0).unwrap_or_default();
            let rules = parse(&text, "RULES.md");
            (text, rules)
        })
    };
    let had = last(path);
    let mut got = read();
    // Empty or unreadable where it held rules a moment ago: an editor may be
    // writing it. Once more, a little later.
    if had.as_ref().is_some_and(|h| !h.rules.is_empty()) && got.as_ref().is_ok_and(|(_, r)| r.is_empty()) || had.is_some() && got.is_err() {
        std::thread::sleep(Duration::from_millis(150));
        got = read();
    }
    match got {
        Ok((text, rules)) => {
            let ours = is_saved(path);
            if let Some(h) = had.filter(|h| h.text != text && !ours && h.is_doubtful(path)) {
                if let (all, true) = together(&h.rules, &rules, &|_| false) {
                    hold_on(path, &h.text);
                    return Steady::Doubted(all);
                }
            }
            if !ours {
                forget_saved(path);
            }
            settled(path);
            remember(path, text, rules.clone());
            Steady::Read(rules)
        }
        Err(e) => match had {
            Some(h) => Steady::Kept(h.rules, e),
            None => Steady::Unreadable(e),
        },
    }
}

/// The approved rule files of a project, each with the text that was approved.
/// One that changed since does not count until the owner approves it again;
/// where a command of the agent may have changed it, the approved text goes on
/// holding until then.
pub(super) fn approved(project: &Path) -> Vec<(PathBuf, String)> {
    let files = project_files(project);
    let trusted = read_trust();
    let mut out = Vec::new();
    for path in project_candidates(project) {
        if let Some(f) = files.iter().find(|f| f.path == path && f.trusted) {
            remember(&path, f.text.clone(), Vec::new());
            out.push((path, f.text.clone()));
        } else if let Some(l) = last(&path) {
            let print = trusted.get(&trust_key(&path)).and_then(Value::as_str);
            if print == Some(fingerprint(&l.text).as_str()) && (l.is_doubtful(&path) || read_rule_file(&path).is_err()) {
                out.push((path, l.text));
            }
        }
    }
    out
}

/// Why nobody can say which rules of the project hold: the approvals or an
/// approved file cannot be read, and no good reading of them is known.
pub(super) fn unknown(project: &Path) -> Option<String> {
    let there: Vec<PathBuf> = project_candidates(project).into_iter().filter(|p| trust_key(p) != trust_key(&global_file()) && p.exists()).collect();
    if there.is_empty() {
        return None;
    }
    let Some(trusted) = trust_known() else {
        return Some(say!("the list of project rules you approved (rules-trust.json) is damaged; approve this project's rules again in Settings → Rules", "danh sách quy tắc dự án bạn đã duyệt (rules-trust.json) bị hỏng; hãy duyệt lại quy tắc của dự án này trong Cài đặt → Quy tắc"));
    };
    there.iter().find_map(|p| {
        let print = trusted.get(&trust_key(p)).and_then(Value::as_str)?;
        let e = read_rule_file(p).err()?;
        last(p).is_none_or(|l| fingerprint(&l.text) != print).then(|| format!("{}: {e}", p.display()))
    })
}

/// The same rule, wherever it stands now: as the owner wrote it, not what was
/// made of it since.
fn same(a: &Rule, b: &Rule) -> bool {
    fn words(r: &Rule) -> impl PartialEq + '_ {
        ((&r.title, &r.text, &r.raw, &r.scope, &r.format, r.enabled, r.pin), (&r.forbidden, &r.required, &r.globs, &r.deny_commands, &r.deny_paths, &r.when, &r.instead, &r.more))
    }
    words(a) == words(b)
}

/// `new` with the rules of `had` it leaves out, those aside the owner
/// `lifted`; and whether there are any. The old ones keep their order, for the
/// model knows them by their numbers.
fn together(had: &[Rule], new: &[Rule], lifted: &dyn Fn(&Rule) -> bool) -> (Vec<Rule>, bool) {
    let is_in = |list: &[Rule], r: &Rule| list.iter().any(|x| same(x, r));
    if !had.iter().any(|r| !is_in(new, r) && !lifted(r)) {
        return (new.to_vec(), false);
    }
    let old = had.iter().filter(|r| is_in(new, r) || !lifted(r));
    (old.chain(new.iter().filter(|r| !is_in(had, r))).cloned().collect(), true)
}

/// What a turn works under once its rules were read again.
pub struct Renewed {
    pub guard: Option<Guard>,
    /// For the owner.
    pub notices: Vec<String>,
}

/// Reads the rules again for a turn that works under `old`. Only the owner
/// takes a rule back in the middle of it: in Settings, where a file is saved or
/// an approval withdrawn.
pub fn renewed(cfg: &Config, old: Option<&Guard>, local: bool, project: &Path) -> Renewed {
    let s = Settings::load(cfg);
    let mut guard = s.guard_for(local, Some(project));
    if let (Some(g), Some(old)) = (&mut guard, old) {
        g.goes_on(old);
    }
    let mut notices = Vec::new();
    if s.doubted {
        notices.extend(told(&global_file(), s.text.as_deref().unwrap_or(""), true));
    }
    let Some(old) = old.filter(|_| s.enabled) else { return Renewed { guard, notices } };
    let own = is_saved(&global_file());
    let (trust_is_ours, trusted, files) = (is_saved(&trust_store()), read_trust(), project_files(project));
    let lifted = |r: &Rule| match r.origin.as_str() {
        // Settings of older versions: they live in PUNI's memory.
        "" => true,
        "RULES.md" => own,
        p => trust_is_ours && (!trusted.contains_key(&trust_key(Path::new(p))) || files.iter().any(|f| f.trusted && f.path == Path::new(p))),
    };
    let new = guard.as_ref();
    let (rules, lost) = together(&old.rules, new.map_or(&[], |g| &g.rules), &lifted);
    let (channel_rules, lost_there) = together(&old.channel_rules, new.map_or(&[], |g| &g.channel_rules), &lifted);
    if !lost && !lost_there {
        return Renewed { guard, notices };
    }
    let mut texts = guard.as_ref().map(|g| g.texts.clone()).unwrap_or_default();
    for (path, text) in &old.texts {
        let now = texts.iter().position(|(p, _)| p == path);
        if now.is_some_and(|i| texts[i].1 == *text) {
            continue;
        }
        let origin = if *path == global_file() { "RULES.md".into() } else { path.to_string_lossy() };
        if old.rules.iter().chain(&old.channel_rules).any(|r| r.origin == origin && !lifted(r)) {
            notices.extend(told(path, text, false));
            // What holds in this turn still comes from the old one.
            now.map(|i| texts.remove(i));
            texts.push((path.clone(), text.clone()));
        }
    }
    let mut g = guard.take().unwrap_or_else(|| Guard { broken: None, ..old.clone() });
    g.reminder = (!rules.is_empty()).then(|| reminder(&rules));
    g.closed = Closed::of(&rules);
    (g.rules, g.channel_rules, g.texts) = (rules, channel_rules, texts);
    Renewed { guard: Some(g), notices }
}

/// The notice that a file with rules is another one now, once for every time it
/// is written; `text`: the one that goes on holding, which is kept.
fn told(path: &Path, text: &str, unattended: bool) -> Option<String> {
    let when = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if !once(format!("changed\n{}\n{when:?}\n{}", path.display(), fingerprint(text))) {
        return None;
    }
    let own = path == global_file();
    let name = if own { "RULES.md".to_string() } else { path.display().to_string() };
    let mut out = match (unattended, own) {
        (true, _) => say!(
            "{name} was changed outside Settings while a command of PUNI ran in the background, so it may not have been you. The rules it leaves out go on holding until you press Save in Settings → Rules.",
            "{name} vừa bị sửa ở ngoài Cài đặt trong lúc một lệnh của PUNI còn chạy nền, nên có thể không phải do bạn. Những quy tắc bản mới bỏ đi vẫn còn hiệu lực cho tới khi bạn bấm Lưu ở Cài đặt → Quy tắc."
        ),
        (_, true) => say!(
            "{name} was changed outside Settings while PUNI was at work. The rules it leaves out go on holding until this answer is done; the new text counts from your next message.",
            "{name} vừa được sửa ở ngoài Cài đặt trong lúc PUNI đang làm. Những quy tắc bản mới bỏ đi vẫn còn hiệu lực tới hết lượt này; bản mới có hiệu lực từ tin nhắn tiếp theo."
        ),
        _ => say!(
            "{name} was changed while PUNI was at work. Its rules go on holding until this answer is done; the new text counts once you approve it in Settings → Rules.",
            "{name} vừa được sửa trong lúc PUNI đang làm. Các quy tắc cũ của tệp vẫn còn hiệu lực tới hết lượt này; bản mới có hiệu lực khi bạn duyệt ở Cài đặt → Quy tắc."
        ),
    };
    if let Some(kept) = keep_text(path, text) {
        let kept = kept.display();
        out.push_str(&say!(" The text before is kept in {kept}.", " Bản cũ được giữ ở {kept}."));
    }
    Some(out)
}

/// Keeps a text with rules that is in its file no more: `RULES.<time>.md` in the
/// data folder, beside the owner's own (a project's folder is not PUNI's to
/// litter). Once for every text.
fn keep_text(path: &Path, text: &str) -> Option<PathBuf> {
    static KEPT: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);
    if text.trim().is_empty() {
        return None;
    }
    let mut kept = KEPT.lock().unwrap_or_else(|p| p.into_inner());
    let kept = kept.get_or_insert_with(Default::default);
    let print = fingerprint(text);
    if let Some(p) = kept.get(&print).filter(|p| p.is_file()) {
        return Some(p.clone());
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "RULES".into());
    let name = format!("{stem}.{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let dir = crate::config::data_dir();
    // (Kept already, before PUNI was started this time.)
    let is_copy = |p: &PathBuf| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&format!("{stem}.2"))) && std::fs::read_to_string(p).is_ok_and(|t| t == text);
    if let Some(p) = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).find(is_copy) {
        kept.insert(print, p.clone());
        return Some(p);
    }
    let to = (1..100).map(|n| dir.join(if n == 1 { format!("{name}.md") } else { format!("{name}-{n}.md") })).find(|p| !p.exists())?;
    std::fs::write(&to, text).ok()?;
    kept.insert(print, to.clone());
    Some(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_doubt_outlives_a_restart() {
        let dir = std::env::temp_dir().join(format!("puni-change-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let (file, held) = (dir.join("RULES.md"), dir.join("rules-held.md"));
        std::fs::write(&file, "## Khác\nLuôn lịch sự.\n").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(&held, "## Git\nCấm lệnh: git push\n").unwrap();
        // As PUNI finds both when it starts.
        let before = from_before(&held).unwrap();
        assert!(before.open && before.is_doubtful(&file));
        LAST.lock().unwrap().get_or_insert_with(Default::default).insert(file.clone(), before);
        let Steady::Doubted(rules) = read_steady(&file) else { panic!("it was taken for the owner's") };
        assert_eq!(rules.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Git", "Khác"]);
        // With all of it back in the file there is nothing to doubt.
        std::fs::write(&file, "## Git\nCấm lệnh: git push\n\n## Khác\nLuôn lịch sự.\n").unwrap();
        assert!(matches!(read_steady(&file), Steady::Read(r) if r.len() == 2) && !last(&file).unwrap().open);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
