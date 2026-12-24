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

use crate::state::WorkspaceScope;

const KEEP_TURNS: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub path: String,
    pub existed: bool,
    /// File name of the saved content inside the checkpoint folder.
    pub blob: String,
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
    let raw: Vec<String> = match tool {
        "write_file" | "edit_file" => args.get("path").or_else(|| args.get("file_path")).and_then(Value::as_str).map(|p| vec![p.to_string()]).unwrap_or_default(),
        "apply_patch" => return crate::tools::patch::touched(args, scope),
        _ => Vec::new(),
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for p in raw {
        if let Ok(abs) = crate::workspaces::resolve_file(p.trim(), scope) {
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

fn read_manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).ok()?).ok()
}

/// Saves the current content of `files` for this turn (once per file).
pub fn save_in(base: &Path, turn_id: &str, prompt: &str, files: &[PathBuf]) -> std::io::Result<()> {
    if files.is_empty() {
        return Ok(());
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
    for f in files {
        let path = f.to_string_lossy().to_string();
        if m.files.iter().any(|e| e.path == path) {
            continue;
        }
        let blob = format!("{}.bin", m.files.len());
        let existed = f.is_file();
        if existed {
            fs::copy(f, dir.join(&blob))?;
        }
        m.files.push(Entry { path, existed, blob });
    }
    fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&m).unwrap_or_default())?;
    prune(base);
    Ok(())
}

pub fn save(session_key: &str, turn_id: &str, prompt: &str, files: &[PathBuf]) -> std::io::Result<()> {
    save_in(&root(session_key), turn_id, prompt, files)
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

/// Puts every file changed since (and including) checkpoint `index` (0 =
/// newest) back as it was before that turn. The current state is saved
/// first as a checkpoint of its own, so a rewind can be rewound. Returns the
/// files restored.
pub fn rewind_in(base: &Path, index: usize) -> Result<Vec<String>, String> {
    let all = list_in(base);
    if index >= all.len() {
        return Err(format!("there are only {} checkpoints", all.len()));
    }
    // Oldest snapshot of each file among the turns being undone.
    let mut plan: Vec<(Entry, PathBuf)> = Vec::new();
    for cp in all[..=index].iter().rev() {
        for e in &cp.manifest.files {
            if !plan.iter().any(|(p, _)| p.path == e.path) {
                plan.push((e.clone(), cp.dir.clone()));
            }
        }
    }
    let current: Vec<PathBuf> = plan.iter().map(|(e, _)| PathBuf::from(&e.path)).collect();
    let backup_id = format!("rewind{}", chrono::Utc::now().timestamp_millis());
    save_in(base, &backup_id, "(state before /rewind)", &current).map_err(|e| e.to_string())?;
    let mut restored = Vec::new();
    for (e, dir) in plan {
        let target = PathBuf::from(&e.path);
        let _open = crate::rules::let_go(&target);
        let res = if e.existed {
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::copy(dir.join(&e.blob), &target).map(|_| ())
        } else if target.exists() {
            fs::remove_file(&target)
        } else {
            Ok(())
        };
        res.map_err(|err| format!("{}: {err}", e.path))?;
        restored.push(e.path);
    }
    Ok(restored)
}

pub fn rewind(session_key: &str, index: usize) -> Result<Vec<String>, String> {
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
