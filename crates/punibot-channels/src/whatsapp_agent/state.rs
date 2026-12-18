//! Durable poll cursor and dedup state (ported from nanobot's
//! `whatsapp_agent/state.py`).
//!
//! The long-poll contract forces a crash-safe store on our side:
//! `next_offset` must be replayed unchanged (64-bit), polling does not
//! consume updates (a re-read replays them for 30 days), and marking a
//! message read may delete it, so a message is recorded before it is
//! acknowledged. The token is kept only as a SHA-256 fingerprint.

use serde_json::{json, Value};
#[cfg(test)]
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::protocol::sha256_hex;

/// Dedup window (wamids and receipts).
const SEEN_MAX: usize = 2000;

pub fn token_fingerprint(token: &str) -> String {
    if token.is_empty() { String::new() } else { sha256_hex(token.as_bytes()) }
}

/// `<data>/whatsapp-agent/` unless `stateDir` is set.
pub fn default_state_dir() -> PathBuf {
    punibot_core::config::data_dir().join("whatsapp-agent")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentState {
    pub offset: Option<i64>,
    pub initialized: bool,
    /// First-start boundary: older (or undated) messages are history and
    /// never answered.
    pub ignore_before: Option<i64>,
    pub token_fingerprint: String,
    /// Most recent inbound sender; the only value the API accepts in `to`.
    pub creator_id: String,
    /// Handled wamids, oldest first.
    pub seen: VecDeque<String>,
    /// Latest receipt per outbound wamid, oldest first.
    pub last_status: Vec<(String, String)>,
}

fn opt_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

impl AgentState {
    /// Load the state, or a fresh one when missing or unreadable.
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else { return Self::default() };
        let Ok(v) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else { return Self::default() };
        if !v.is_object() {
            return Self::default();
        }
        let s = |k: &str| match v.get(k) {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let seen: Vec<String> = v
            .get("seen")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|x| match x {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect();
        let skip = seen.len().saturating_sub(SEEN_MAX);
        let last_status = v
            .get("last_status")
            .and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, x)| x.as_str().map(|x| (k.clone(), x.to_string()))).collect())
            .unwrap_or_default();
        Self {
            offset: opt_int(v.get("offset")),
            initialized: v.get("initialized").and_then(Value::as_bool).unwrap_or(false),
            ignore_before: opt_int(v.get("ignore_before")),
            token_fingerprint: s("token_fingerprint"),
            creator_id: s("creator_id"),
            seen: seen.into_iter().skip(skip).collect(),
            last_status,
        }
    }

    pub fn to_json(&self) -> Value {
        let statuses: serde_json::Map<String, Value> = self.last_status.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        json!({
            "offset": self.offset,
            "initialized": self.initialized,
            "ignore_before": self.ignore_before,
            "token_fingerprint": self.token_fingerprint,
            "creator_id": self.creator_id,
            "seen": self.seen,
            "last_status": statuses,
        })
    }

    /// Atomically replace the file (write a temp file, flush to disk, rename).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let err = |e: std::io::Error| format!("cannot save WhatsApp Agent state to {}: {e}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp).map_err(err)?;
            f.write_all(self.to_json().to_string().as_bytes()).map_err(err)?;
            f.write_all(b"\n").map_err(err)?;
            f.sync_all().map_err(err)?;
        }
        std::fs::rename(&tmp, path).map_err(err)
    }

    /// Drop the cursor when the token belongs to another agent (or is new).
    /// Returns true when it was reset.
    pub fn reset_for_token(&mut self, token: &str) -> bool {
        let fp = token_fingerprint(token);
        if !fp.is_empty() && fp == self.token_fingerprint {
            return false;
        }
        *self = Self { token_fingerprint: fp, ..Self::default() };
        true
    }

    pub fn note_creator(&mut self, sender: &str) {
        if !sender.is_empty() {
            self.creator_id = sender.to_string();
        }
    }

    pub fn accept_offset(&mut self, next: i64) {
        self.offset = Some(next);
        self.initialized = true;
    }

    pub fn note_message(&mut self, wamid: &str) {
        if wamid.is_empty() {
            return;
        }
        self.seen.retain(|w| w != wamid);
        self.seen.push_back(wamid.to_string());
        while self.seen.len() > SEEN_MAX {
            self.seen.pop_front();
        }
    }

    pub fn has_message(&self, wamid: &str) -> bool {
        !wamid.is_empty() && self.seen.iter().any(|w| w == wamid)
    }

    pub fn note_status(&mut self, wamid: &str, status: &str) {
        if wamid.is_empty() || status.is_empty() {
            return;
        }
        if let Some(e) = self.last_status.iter_mut().find(|(w, _)| w == wamid) {
            e.1 = status.to_string();
        } else {
            self.last_status.push((wamid.to_string(), status.to_string()));
        }
        while self.last_status.len() > SEEN_MAX {
            self.last_status.remove(0);
        }
    }

    #[cfg(test)]
    pub fn status_map(&self) -> HashMap<&str, &str> {
        self.last_status.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        std::env::temp_dir().join(format!("punibot-wa-state-{}", uuid::Uuid::new_v4().simple())).join("state.json")
    }

    #[test]
    fn cursor_round_trips_through_disk() {
        let path = tmp();
        let mut s = AgentState::default();
        s.reset_for_token("tok");
        s.accept_offset(9007199254740993);
        s.ignore_before = Some(1700000000);
        s.note_creator("user:55");
        s.note_message("w1");
        s.note_message("w2");
        s.note_status("o1", "delivered");
        s.save(&path).unwrap();
        let back = AgentState::load(&path);
        assert_eq!(back, s);
        assert!(back.has_message("w1") && !back.has_message("w3"));
        assert_eq!(back.status_map().get("o1"), Some(&"delivered"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_or_missing_state_starts_fresh() {
        let path = tmp();
        assert_eq!(AgentState::load(&path), AgentState::default());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(AgentState::load(&path), AgentState::default());
        std::fs::write(&path, "[1,2]").unwrap();
        assert_eq!(AgentState::load(&path), AgentState::default());
        // Legacy state without creator_id / ignore_before still loads.
        std::fs::write(&path, "\u{feff}{\"offset\": \"12\", \"initialized\": true, \"seen\": [\"a\", 5]}").unwrap();
        let s = AgentState::load(&path);
        assert_eq!((s.offset, s.initialized, s.creator_id.as_str()), (Some(12), true, ""));
        assert_eq!(s.seen, ["a", "5"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn state_file_contains_no_raw_token() {
        let path = tmp();
        let mut s = AgentState::default();
        s.reset_for_token("super-secret-token");
        s.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("super-secret-token"));
        assert!(raw.contains(&token_fingerprint("super-secret-token")));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rotating_the_token_discards_a_foreign_cursor() {
        let mut s = AgentState::default();
        assert!(s.reset_for_token("a"));
        s.accept_offset(5);
        s.note_message("w");
        s.note_creator("user:1");
        assert!(!s.reset_for_token("a"));
        assert_eq!(s.offset, Some(5));
        assert!(s.reset_for_token("b"));
        assert_eq!((s.offset, s.initialized, s.seen.len(), s.creator_id.as_str()), (None, false, 0, ""));
        assert_eq!(s.token_fingerprint, token_fingerprint("b"));
    }

    #[test]
    fn dedup_window_is_bounded_and_drops_the_oldest() {
        let mut s = AgentState::default();
        for i in 0..SEEN_MAX + 5 {
            s.note_message(&format!("w{i}"));
        }
        assert_eq!(s.seen.len(), SEEN_MAX);
        assert!(!s.has_message("w0") && s.has_message(&format!("w{}", SEEN_MAX + 4)));
        // Seeing an old id again moves it to the end.
        s.note_message("w10");
        assert_eq!(s.seen.back().map(String::as_str), Some("w10"));
        assert_eq!(s.seen.len(), SEEN_MAX);
    }
}
