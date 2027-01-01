//! Checkpoints: before the agent's file tools change a file for the first
//! time in a turn, its old content is copied aside, so `/rewind` can put the
//! code back as it was before any recent turn (like Claude Code's
//! checkpoints). Only `write_file`, `edit_file` and `apply_patch` are
//! tracked; changes made by shell commands are not.
//!
//! Layout: `<data>/checkpoints/<session>/<seq>-<turn>/manifest.json` plus one
//! blob per file. The manifest lists `{path, existed, blob}` and the turn's
//! prompt. The newest 50 turns of a session are kept.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::state::WorkspaceScope;
use crate::tools::text_file;

const KEEP_TURNS: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub path: String,
    pub existed: bool,
    /// File name of the saved content inside the checkpoint folder.
    pub blob: String,
    /// Where it leads, when it is a link: `apply_patch` deletes those, too. (With
    /// `existed` false there was no file at its end.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Manifest {
    pub turn_id: String,
    pub created_ms: i64,
    pub prompt: String,
    pub files: Vec<Entry>,
}

/// A turn that has a checkpoint.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub dir: PathBuf,
    pub manifest: Manifest,
}

fn root_with(base: &Path, session_key: &str) -> PathBuf {
    let safe: String = session_key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    base.join("checkpoints").join(safe)
}

fn root(session_key: &str) -> PathBuf {
    root_with(&crate::config::data_dir(), session_key)
}

/// Deletes the copies that belong to chats which are gone (at start): nobody
/// can go back with them any more. A week's grace, in case a chat is restored.
pub fn sweep(chats: &[String]) {
    const GRACE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);
    sweep_in(&crate::config::data_dir(), chats, GRACE)
}

fn sweep_in(base: &Path, chats: &[String], grace: std::time::Duration) {
    let kept: std::collections::HashSet<PathBuf> = chats.iter().map(|k| root_with(base, k)).collect();
    for e in fs::read_dir(base.join("checkpoints")).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d >= grace));
        if old && !kept.contains(&e.path()) && e.path().is_dir() {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

/// The files a tool call is about to change.
pub fn paths_for(tool: &str, args: &Value, scope: &WorkspaceScope) -> Vec<PathBuf> {
    // Through a link that leads nowhere the file at its end comes to be, and the link stays.
    let written = |p: PathBuf| if p.is_symlink() && !p.exists() { crate::workspaces::canonical(&p) } else { p };
    let raw: Vec<String> = match tool {
        "write_file" | "edit_file" => args.get("path").or_else(|| args.get("file_path")).and_then(Value::as_str).map(|p| vec![p.to_string()]).unwrap_or_default(),
        "apply_patch" => return crate::tools::patch::touched(args, scope).into_iter().map(written).collect(),
        _ => Vec::new(),
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for p in raw {
        if let Ok(abs) = crate::workspaces::resolve_file(p.trim(), scope).map(written) {
            if !out.contains(&abs) {
                out.push(abs);
            }
        }
    }
    out
}

fn turn_dir_in(base: &Path, turn_id: &str) -> Option<PathBuf> {
    fs::read_dir(base).ok()?.flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&format!("-{turn_id}"))))
}

/// What tells one file from another, for comparing only: one that is not there
/// yet is `C:\ws\a.txt` in a call, and `\\?\C:\ws\a.txt` once it is. Taken for two,
/// a file would be put back as it was, and then again as the agent first wrote it.
fn key(path: &Path) -> String {
    // (A link is another one than the file it leads to, whether that is there or not.)
    let folder = path.parent().filter(|_| path.is_symlink());
    let real = match folder.zip(path.file_name()) {
        Some((folder, name)) => crate::workspaces::canonical(folder).join(name),
        None => crate::workspaces::canonical(path),
    };
    let one = crate::workspaces::clean_win_path(&real);
    if cfg!(windows) { one.to_lowercase() } else { one }
}

fn read_manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).ok()?).ok()
}

/// Saves the current content of `files` for this turn (once per file). Returns
/// those that are there but cannot be read now: taken for new ones, `/rewind`
/// would delete them.
pub fn save_in(base: &Path, turn_id: &str, prompt: &str, files: &[PathBuf]) -> std::io::Result<Vec<(PathBuf, std::io::Error)>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(base)?;
    let dir = match turn_dir_in(base, turn_id) {
        Some(d) => d,
        None => {
            // Next number after the highest one (pruning removes the lowest).
            let seq = fs::read_dir(base)?
                .flatten()
                .filter_map(|e| e.file_name().to_str().and_then(|n| n.split('-').next()).and_then(|n| n.parse::<u64>().ok()))
                .max()
                .unwrap_or(0);
            let d = base.join(format!("{:09}-{turn_id}", seq + 1));
            fs::create_dir_all(&d)?;
            d
        }
    };
    let mut m = read_manifest(&dir).unwrap_or_else(|| Manifest {
        turn_id: turn_id.to_string(),
        created_ms: chrono::Utc::now().timestamp_millis(),
        prompt: prompt.chars().take(200).collect(),
        files: Vec::new(),
    });
    let mut missed = Vec::new();
    let mut saved: Vec<String> = m.files.iter().map(|e| key(Path::new(&e.path))).collect();
    for f in files {
        let name = key(f);
        if saved.contains(&name) {
            continue;
        }
        let blob = format!("{}.bin", m.files.len());
        let to = dir.join(&blob);
        let existed = if fs::copy(f, &to).is_ok() {
            true
        } else {
            match text_file::read_if_there(f) {
                Ok(None) => false,
                // Somebody held it for a moment only.
                Ok(Some(bytes)) => {
                    fs::write(&to, bytes)?;
                    true
                }
                // (The tools refuse to write to a folder.)
                Err(_) if f.is_dir() => continue,
                Err(e) => {
                    missed.push((f.clone(), e));
                    continue;
                }
            }
        };
        saved.push(name);
        let link = fs::read_link(f).ok().map(|to| to.to_string_lossy().into_owned());
        m.files.push(Entry { path: f.to_string_lossy().to_string(), existed, blob, link });
    }
    if m.files.is_empty() {
        let _ = fs::remove_dir(&dir);
    } else {
        fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&m).unwrap_or_default())?;
    }
    Ok(missed)
}

/// One at a time: the helpers of a turn save into the same folder, and one of
/// them may be waiting for a file somebody holds.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn save(session_key: &str, turn_id: &str, prompt: &str, files: &[PathBuf]) -> std::io::Result<Vec<(PathBuf, std::io::Error)>> {
    let _one = alone();
    let base = root(session_key);
    let missed = save_in(&base, turn_id, prompt, files);
    prune(&base);
    missed
}

fn prune(base: &Path) {
    let mut dirs: Vec<PathBuf> = fs::read_dir(base).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    dirs.sort();
    while dirs.len() > KEEP_TURNS {
        let d = dirs.remove(0);
        let _ = fs::remove_dir_all(d);
    }
}

/// Checkpoints of a session, newest first.
pub fn list_in(base: &Path) -> Vec<Checkpoint> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(base).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    dirs.sort();
    dirs.reverse();
    dirs.into_iter().filter_map(|dir| read_manifest(&dir).map(|manifest| Checkpoint { dir, manifest })).collect()
}

pub fn list(session_key: &str) -> Vec<Checkpoint> {
    list_in(&root(session_key))
}

/// Puts one file back as the checkpoint in `dir` holds it. When that fails, what stood
/// there stands there still.
fn put_back(e: &Entry, dir: &Path) -> std::io::Result<()> {
    let target = PathBuf::from(&e.path);
    let is_link = target.is_symlink();
    // A link that is still there needs nothing: the file it leads to has an entry of
    // its own when it was changed.
    if is_link && e.link.is_some() {
        return Ok(());
    }
    let blob = dir.join(&e.blob);
    let was = if e.existed { fs::read(&blob)? } else { Vec::new() };
    if let Some(parent) = target.parent().filter(|_| e.existed) {
        let _ = fs::create_dir_all(parent);
    }
    // A link where a file has come in its stead, or a file where a link has (that rewind
    // is taken back; written through the link, the text would be in the file it leads to):
    // made beside it, so that the one there goes only when the other can take its place.
    let beside = target.with_file_name(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let made = match &e.link {
        // (Where Windows makes no links, a file with the text comes in its place.)
        #[cfg(windows)]
        Some(to) => std::os::windows::fs::symlink_file(to, &beside).ok().map(Ok),
        None if e.existed && (is_link || !target.is_file()) => Some(fs::copy(&blob, &beside).map(|_| ())),
        _ => None,
    };
    if let Some(made) = made {
        let _open = crate::rules::let_go(&target);
        let done = made.and_then(|()| fs::rename(&beside, &target));
        if done.is_err() {
            let _ = fs::remove_file(&beside);
        }
        return done;
    }
    if !e.existed {
        // (Also a link whose file has gone before it.)
        let there = target.is_file() || is_link && !target.is_dir();
        return if there { text_file::remove(&target) } else { Ok(()) };
    }
    // One that is as it was needs nothing, whoever holds it.
    if text_file::read(&target).is_ok_and(|now| now == was) {
        return Ok(());
    }
    // (A copy onto it would empty it first, and may fail then.)
    text_file::write(&target, &was)
}

/// Ends a rewind that cannot be finished: the files it put back already are
/// again as they were before it, and its own checkpoint goes, so that the
/// others keep their numbers and the same command works later. Returns what
/// to tell the user.
fn stopped(base: &Path, id: &str, done: &[(Entry, PathBuf)], path: &str, why: &std::io::Error) -> String {
    let dir = turn_dir_in(base, id);
    let was = dir.as_deref().and_then(read_manifest).map(|m| m.files).unwrap_or_default();
    // (Where Windows makes no links, the only trace of one that went is this checkpoint.)
    let again = |w: &Entry, d: &Path| put_back(w, d).is_ok() && (w.link.is_none() || Path::new(&w.path).is_symlink());
    let undone = done.iter().all(|(e, _)| was.iter().find(|w| w.path == e.path).zip(dir.as_deref()).is_some_and(|(w, d)| again(w, d)));
    if let Some(d) = dir.filter(|_| undone) {
        let _ = fs::remove_dir_all(d);
    }
    let left = if undone { say!("No file was changed.", "Chưa file nào bị đổi.") } else { say!("Some files are back already; `/rewind 1` undoes that.", "Một số file đã được trả về; `/rewind 1` sẽ hoàn tác việc đó.") };
    format!("{path}: {}. {left}", text_file::explain_to_user(why))
}

/// Puts every file changed since (and including) checkpoint `index` (0 =
/// newest) back as it was before that turn, or none of them. The current state
/// is saved first as a checkpoint of its own, so a rewind can be rewound.
/// Returns the files restored.
pub fn rewind_in(base: &Path, index: usize) -> Result<Vec<String>, String> {
    let all = list_in(base);
    if index >= all.len() {
        return Err(format!("there are only {} checkpoints", all.len()));
    }
    // Oldest snapshot of each file among the turns being undone.
    let mut plan: Vec<(Entry, PathBuf)> = Vec::new();
    let mut planned = std::collections::HashSet::new();
    for cp in all[..=index].iter().rev() {
        for e in &cp.manifest.files {
            if planned.insert(key(Path::new(&e.path))) {
                plan.push((e.clone(), cp.dir.clone()));
            }
        }
    }
    let current: Vec<PathBuf> = plan.iter().map(|(e, _)| PathBuf::from(&e.path)).collect();
    let backup_id = format!("rewind{}", chrono::Utc::now().timestamp_millis());
    let missed = save_in(base, &backup_id, "(state before /rewind)", &current).map_err(|e| e.to_string())?;
    if let Some((path, why)) = missed.first() {
        return Err(stopped(base, &backup_id, &[], &path.to_string_lossy(), why));
    }
    for (n, (e, dir)) in plan.iter().enumerate() {
        if let Err(why) = put_back(e, dir) {
            return Err(stopped(base, &backup_id, &plan[..n], &e.path, &why));
        }
    }
    // (Not before: the oldest one may be the one it goes back to.)
    prune(base);
    Ok(plan.into_iter().map(|(e, _)| e.path).collect())
}

pub fn rewind(session_key: &str, index: usize) -> Result<Vec<String>, String> {
    let _one = alone();
    rewind_in(&root(session_key), index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewinds_edits_and_new_files() {
        let tmp = std::env::temp_dir().join(format!("punibot-cp-{}", uuid::Uuid::new_v4().simple()));
        let base = tmp.join("cp");
        let ws = tmp.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let a = ws.join("a.txt");
        let b = ws.join("b.txt");
        fs::write(&a, "v1").unwrap();

        // Turn 1 edits a.txt.
        save_in(&base, "t1", "edit a", &[a.clone()]).unwrap();
        fs::write(&a, "v2").unwrap();
        save_in(&base, "t1", "edit a", &[a.clone()]).unwrap(); // second edit: no new snapshot
        // Turn 2 edits a.txt again and creates b.txt.
        save_in(&base, "t2", "more", &[a.clone(), b.clone()]).unwrap();
        fs::write(&a, "v3").unwrap();
        fs::write(&b, "new").unwrap();

        let cps = list_in(&base);
        assert_eq!(cps.len(), 2);
        assert_eq!(cps[0].manifest.turn_id, "t2");
        assert_eq!(cps[1].manifest.files.len(), 1);

        // Undo turn 2 only.
        rewind_in(&base, 0).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "v2");
        assert!(!b.exists());
        // The rewind itself is a checkpoint; undo the two original turns (index 2 = t1).
        let cps = list_in(&base);
        assert_eq!(cps.len(), 3);
        rewind_in(&base, 2).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "v1");

        let scope = WorkspaceScope::new(&ws.to_string_lossy(), true);
        let p = paths_for("apply_patch", &serde_json::json!({ "edits": [{ "path": "a.txt" }, { "path": "a.txt" }, { "path": "c.txt" }] }), &scope);
        assert_eq!(p.len(), 2);
        assert!(paths_for("write_file", &serde_json::json!({ "path": "../outside.txt" }), &scope).is_empty());
        // However a call writes a path: checkpoints, questions and rules see the file it changes.
        if cfg!(windows) {
            let there = fs::canonicalize(&a).unwrap();
            let plain = crate::workspaces::clean_win_path(&there).replace('\\', "/");
            let git_bash = format!("/{}{}", plain[..1].to_lowercase(), &plain[2..]);
            assert_eq!(paths_for("write_file", &serde_json::json!({ "path": git_bash }), &scope), [there.clone()]);
            assert_eq!(paths_for("apply_patch", &serde_json::json!({ "path": git_bash, "edits": [{ "old_text": "v1", "new_text": "v2" }, { "action": "?" }] }), &scope), [there]);
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A path is written otherwise while its file is not there: still one file,
    /// with one state to go back to.
    #[test]
    fn a_file_is_one_file_however_its_path_is_written() {
        let tmp = std::env::temp_dir().join(format!("punibot-cpkey-{}", uuid::Uuid::new_v4().simple()));
        let ws = tmp.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        let scope = WorkspaceScope::new(&ws.to_string_lossy(), true);
        let (a, new) = (ws.join("a.txt"), ws.join("new.txt"));
        let change = |base: &Path, turn: &str, tool: &str, name: &str, text: &str| {
            let files = paths_for(tool, &serde_json::json!({ "path": name }), &scope);
            assert_eq!(files.len(), 1);
            assert!(save_in(base, turn, "x", &files).unwrap().is_empty());
            fs::write(ws.join(name), text).unwrap();
        };
        // Made and changed once more, in one turn.
        let base = tmp.join("cp1");
        change(&base, "t1", "write_file", "new.txt", "draft");
        change(&base, "t1", "edit_file", "new.txt", "final");
        assert_eq!(list_in(&base)[0].manifest.files.len(), 1);
        assert_eq!(rewind_in(&base, 0).unwrap().len(), 1);
        assert!(!new.exists());
        // The same in two turns: back to before the first, and to between them.
        let base = tmp.join("cp2");
        change(&base, "t1", "write_file", "new.txt", "draft");
        change(&base, "t2", "edit_file", "new.txt", "final");
        rewind_in(&base, 0).unwrap();
        assert_eq!(fs::read_to_string(&new).unwrap(), "draft");
        assert_eq!(rewind_in(&base, 2).unwrap().len(), 1);
        assert!(!new.exists());
        // The user's own file, taken away in between and written anew.
        let base = tmp.join("cp3");
        fs::write(&a, "v1").unwrap();
        change(&base, "t1", "edit_file", "a.txt", "v2");
        fs::remove_file(&a).unwrap();
        change(&base, "t1", "write_file", "a.txt", "anew");
        assert_eq!(rewind_in(&base, 0).unwrap().len(), 1);
        assert_eq!(fs::read_to_string(&a).unwrap(), "v1");
        // And that rewind can be taken back.
        rewind_in(&base, 0).unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "anew");
        // A checkpoint that holds both spellings already: the older one counts.
        let base = tmp.join("cp4");
        fs::write(&new, "final").unwrap();
        let dir = base.join("000000001-t1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("1.bin"), "draft").unwrap();
        let entry = |path: &Path, existed: bool, blob: &str| Entry { path: path.to_string_lossy().to_string(), existed, blob: blob.into(), link: None };
        let files = vec![entry(&new, false, "0.bin"), entry(&fs::canonicalize(&new).unwrap(), true, "1.bin")];
        fs::write(dir.join("manifest.json"), serde_json::to_string(&Manifest { turn_id: "t1".into(), files, ..Default::default() }).unwrap()).unwrap();
        assert_eq!(rewind_in(&base, 0).unwrap().len(), 1);
        assert!(!new.exists());
        // Capitals make no other file on Windows.
        if cfg!(windows) {
            let base = tmp.join("cp5");
            change(&base, "t1", "write_file", "Src/New.rs", "draft");
            change(&base, "t1", "edit_file", "src/new.rs", "final");
            assert_eq!(rewind_in(&base, 0).unwrap().len(), 1);
            assert!(!ws.join("src/new.rs").exists());
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A file another program holds is neither new nor lost, and a rewind that
    /// cannot be finished changes nothing.
    #[cfg(windows)]
    #[test]
    fn files_somebody_holds_stay_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = std::env::temp_dir().join(format!("punibot-cpheld-{}", uuid::Uuid::new_v4().simple()));
        let (base, ws) = (tmp.join("cp"), tmp.join("ws"));
        fs::create_dir_all(&ws).unwrap();
        let (a, b, new) = (ws.join("a.txt"), ws.join("b.csv"), ws.join("new.txt"));
        let read = |p: &Path| fs::read_to_string(p).unwrap();
        fs::write(&a, "a1").unwrap();
        fs::write(&b, "b1").unwrap();
        // Nobody else may read it now. (A folder is no file to copy.)
        let held = fs::File::open(&b).unwrap();
        held.lock().unwrap();
        let missed = save_in(&base, "t1", "x", &[b.clone(), ws.clone()]).unwrap();
        assert!(missed.len() == 1 && missed[0].0 == b && list_in(&base).is_empty());
        assert_eq!(save_in(&base, "t1", "x", &[a.clone(), b.clone(), new.clone()]).unwrap().len(), 1);
        drop(held);
        assert_eq!(list_in(&base)[0].manifest.files.iter().map(|e| e.existed).collect::<Vec<_>>(), [true, false]);
        assert!(save_in(&base, "t1", "x", std::slice::from_ref(&b)).unwrap().is_empty());
        for (p, text) in [(&a, "a2, longer"), (&b, "b2"), (&new, "new")] {
            fs::write(p, text).unwrap();
        }
        // Open in a spreadsheet, which lets others read it only.
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&b).unwrap();
        let why = rewind_in(&base, 0).unwrap_err();
        drop(held);
        assert!(why.contains("b.csv: ") && !why.contains("/rewind 1"), "{why}");
        assert_eq!((read(&a).as_str(), read(&b).as_str(), read(&new).as_str()), ("a2, longer", "b2", "new"));
        assert_eq!(list_in(&base).len(), 1, "the same command works later");
        assert_eq!(rewind_in(&base, 0).unwrap().len(), 3);
        assert_eq!((read(&a).as_str(), read(&b).as_str(), new.exists()), ("a1", "b1", false));
        // One that is as it was stops nobody.
        fs::write(&a, "a3").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&b).unwrap();
        assert_eq!(rewind_in(&base, 1).unwrap().len(), 3);
        drop(held);
        assert_eq!((read(&a).as_str(), read(&b).as_str()), ("a1", "b1"));
        let _ = fs::remove_dir_all(&tmp);
    }

    /// They work side by side, and one waits for a file somebody holds: what the
    /// other has saved meanwhile stays, or `/rewind` gives back the wrong text.
    #[cfg(windows)]
    #[test]
    fn helpers_of_one_turn_keep_each_others_copies() {
        assert!(crate::config::data_dir().starts_with(std::env::temp_dir()), "never among the owner's own checkpoints");
        let chat = format!("test:{}", uuid::Uuid::new_v4().simple());
        let ws = std::env::temp_dir().join(format!("punibot-cptwo-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&ws).unwrap();
        let (csv, js) = (ws.join("so.csv"), ws.join("app.js"));
        fs::write(&csv, "1").unwrap();
        fs::write(&js, "first").unwrap();
        let held = fs::File::open(&csv).unwrap();
        held.lock().unwrap();
        let waits = std::thread::spawn({
            let (chat, csv) = (chat.clone(), csv.clone());
            move || save(&chat, "t1", "x", &[csv]).unwrap().len()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(save(&chat, "t1", "x", std::slice::from_ref(&js)).unwrap().is_empty());
        fs::write(&js, "second").unwrap();
        assert_eq!(waits.join().unwrap(), 1);
        drop(held);
        // Its next change is none that has to be saved.
        save(&chat, "t1", "x", std::slice::from_ref(&js)).unwrap();
        fs::write(&js, "third").unwrap();
        assert_eq!(rewind(&chat, 0).unwrap().len(), 1);
        assert_eq!(fs::read_to_string(&js).unwrap(), "first");
        let _ = fs::remove_dir_all(root(&chat));
        let _ = fs::remove_dir_all(&ws);
    }

    /// A link the agent has put a file of its own in the stead of: `/rewind` brings it
    /// back, and that can be taken back, too. The file it leads to is no part of it.
    #[test]
    fn a_link_comes_back_where_a_file_stands_now() {
        let tmp = std::env::temp_dir().join(format!("punibot-cplink-{}", uuid::Uuid::new_v4().simple()));
        let (base, link, to) = (tmp.join("cp"), tmp.join("CLAUDE.md"), tmp.join("AGENTS.md"));
        let dir = base.join("000000001-t1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0.bin"), "rules").unwrap();
        let entry = Entry { path: link.to_string_lossy().to_string(), existed: true, blob: "0.bin".into(), link: Some("AGENTS.md".into()) };
        fs::write(dir.join("manifest.json"), serde_json::to_string(&Manifest { turn_id: "t1".into(), files: vec![entry], ..Default::default() }).unwrap()).unwrap();
        fs::write(&to, "rules").unwrap();
        fs::write(&link, "own").unwrap();
        // (Links need Windows' developer mode or an administrator: else a file with the text.)
        #[cfg(windows)]
        let links = std::os::windows::fs::symlink_file("AGENTS.md", tmp.join("probe")).is_ok();
        #[cfg(not(windows))]
        let links = false;
        for (text, is_link) in [("rules", links), ("own", false), ("rules", links)] {
            // (Each rewind makes a checkpoint that is named after the millisecond.)
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert_eq!(rewind_in(&base, 0).unwrap().len(), 1);
            let read = |p: &Path| fs::read_to_string(p).unwrap();
            assert_eq!((read(&link).as_str(), link.is_symlink(), read(&to).as_str()), (text, is_link, "rules"));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A copy that cannot be read, or a file somebody holds, stops a rewind: the file in
    /// the stead of a link, or the link in the stead of a file, stands there still.
    #[cfg(windows)]
    #[test]
    fn a_rewind_that_stops_loses_neither_file_nor_link() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = std::env::temp_dir().join(format!("punibot-cpstop-{}", uuid::Uuid::new_v4().simple()));
        let (base, a, link) = (tmp.join("cp"), tmp.join("a.txt"), tmp.join("CLAUDE.md"));
        let checkpoint = |name: &str, link_to: Option<&str>| {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("0.bin"), "a1").unwrap();
            let entry = |path: &Path, blob: &str, link: Option<&str>| Entry { path: path.to_string_lossy().to_string(), existed: true, blob: blob.into(), link: link.map(str::to_string) };
            let files = vec![entry(&a, "0.bin", None), entry(&link, "1.bin", link_to)];
            fs::write(dir.join("manifest.json"), serde_json::to_string(&Manifest { files, ..Default::default() }).unwrap()).unwrap();
            dir.join("1.bin")
        };
        let blob = checkpoint("000000001-t1", Some("AGENTS.md"));
        for (path, text) in [(&a, "a2"), (&link, "own"), (&tmp.join("AGENTS.md"), "rules")] {
            fs::write(path, text).unwrap();
        }
        let read = |p: &Path| fs::read_to_string(p).unwrap();
        let stops = |text: &str, is_link: bool| {
            let count = list_in(&base).len();
            let why = rewind_in(&base, 0).unwrap_err();
            assert!(why.contains("CLAUDE.md: ") && !why.contains("/rewind 1"), "{why}");
            assert_eq!((read(&a).as_str(), read(&link).as_str(), link.is_symlink(), read(&tmp.join("AGENTS.md")).as_str()), ("a2", text, is_link, "rules"));
            assert_eq!((list_in(&base).len(), fs::read_dir(&tmp).unwrap().count()), (count, 4), "nothing is left behind");
        };
        stops("own", false);
        fs::write(&blob, "rules").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&link).unwrap();
        stops("own", false);
        drop(held);
        rewind_in(&base, 0).unwrap();
        assert_eq!((read(&a).as_str(), read(&link).as_str()), ("a1", "rules"));
        // The other way round. (Links need Windows' developer mode or an administrator.)
        if link.is_symlink() {
            fs::write(&a, "a2").unwrap();
            let blob = checkpoint("000000009-t2", None);
            stops("rules", true);
            fs::write(&blob, "own").unwrap();
            rewind_in(&base, 0).unwrap();
            assert_eq!((read(&link).as_str(), link.is_symlink(), read(&tmp.join("AGENTS.md")).as_str()), ("own", false, "rules"));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The agent deletes the file a link leads to, and writes it again through the link:
    /// going back changes that file only. And a link that goes by a rewind comes back.
    #[cfg(windows)]
    #[test]
    fn a_link_that_leads_nowhere_stays() {
        let tmp = std::env::temp_dir().join(format!("punibot-cpdead-{}", uuid::Uuid::new_v4().simple()));
        let (base, ws) = (tmp.join("cp"), tmp.join("ws"));
        fs::create_dir_all(&ws).unwrap();
        let (link, to) = (ws.join("CLAUDE.md"), ws.join("AGENTS.md"));
        if std::os::windows::fs::symlink_file("AGENTS.md", &link).is_err() {
            return; // (See above.)
        }
        let scope = WorkspaceScope::new(&ws.to_string_lossy(), true);
        fs::write(&to, "rules").unwrap();
        let save = |turn: &str, tool: &str, args: Value| save_in(&base, turn, "x", &paths_for(tool, &args, &scope)).unwrap();
        save("t1", "apply_patch", serde_json::json!({ "edits": [{ "path": "AGENTS.md", "action": "delete" }] }));
        fs::remove_file(&to).unwrap();
        save("t2", "write_file", serde_json::json!({ "path": "CLAUDE.md" }));
        text_file::write(&link, b"new").unwrap();
        // Before the second turn, that taken back, and before both.
        for (index, want) in [(0, None), (0, Some("new")), (3, Some("rules"))] {
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert_eq!(rewind_in(&base, index).unwrap().len(), 1);
            assert_eq!((fs::read_to_string(&to).ok().as_deref(), link.is_symlink()), (want, true));
        }
        // A link has come where nothing was, and the file it leads to has gone since.
        let base = tmp.join("cp2");
        fs::remove_file(&link).unwrap();
        save_in(&base, "t1", "x", std::slice::from_ref(&link)).unwrap();
        std::os::windows::fs::symlink_file("AGENTS.md", &link).unwrap();
        fs::remove_file(&to).unwrap();
        for is_link in [false, true, false] {
            std::thread::sleep(std::time::Duration::from_millis(5));
            rewind_in(&base, 0).unwrap();
            assert_eq!((link.is_symlink(), to.exists()), (is_link, false));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_oldest_checkpoint_is_there_until_it_is_gone_back_to() {
        let tmp = std::env::temp_dir().join(format!("punibot-cpold-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&tmp).unwrap();
        let (base, a) = (tmp.join("cp"), tmp.join("a.txt"));
        for i in 0..KEEP_TURNS {
            fs::write(&a, format!("v{i}")).unwrap();
            save_in(&base, &format!("t{i}"), "", std::slice::from_ref(&a)).unwrap();
        }
        rewind_in(&base, KEEP_TURNS - 1).unwrap();
        assert_eq!((fs::read_to_string(&a).unwrap().as_str(), list_in(&base).len()), ("v0", KEEP_TURNS));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn copies_of_deleted_chats_go() {
        let base = std::env::temp_dir().join(format!("punibot-cpsweep-{}", uuid::Uuid::new_v4().simple()));
        for k in ["websocket:kept", "websocket:gone"] {
            fs::create_dir_all(root_with(&base, k).join("000000001-t")).unwrap();
        }
        let week = std::time::Duration::from_secs(3600);
        sweep_in(&base, &["websocket:kept".into()], week);
        assert!(root_with(&base, "websocket:gone").exists(), "not at once");
        sweep_in(&base, &["websocket:kept".into()], std::time::Duration::ZERO);
        assert!(root_with(&base, "websocket:kept").exists() && !root_with(&base, "websocket:gone").exists());
        let _ = fs::remove_dir_all(base);
    }
}
