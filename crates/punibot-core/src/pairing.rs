use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::data_dir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPairing {
    pub channel: String,
    pub sender_id: String,
    pub created_at: f64,
    pub expires_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PairingStoreData {
    #[serde(default)]
    pub approved: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub pending: BTreeMap<String, PendingPairing>,
}

fn now_sec() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn store_path() -> PathBuf {
    data_dir().join("pairing.json")
}

fn load_store() -> PairingStoreData {
    let Ok(raw) = fs::read_to_string(store_path()) else {
        return PairingStoreData::default();
    };
    let mut data: PairingStoreData = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
    let t = now_sec();
    data.pending.retain(|_, v| v.expires_at >= t);
    data
}

fn save_store(data: &PairingStoreData) {
    let p = store_path();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_string_pretty(data) {
        let _ = fs::write(p, raw);
    }
}

pub fn is_approved(channel: &str, sender_id: &str) -> bool {
    let data = load_store();
    data.approved
        .get(channel)
        .is_some_and(|set| set.contains(sender_id))
}

/// How long a code waits for the owner, in seconds. In a chat the next message
/// brings a new one. A stranger is not mailed again while his code is good (the
/// email channel asks here), so that one has to last until the owner is back at
/// the PC.
pub fn lifetime(channel: &str) -> u64 {
    if channel == "email" { 7 * 86_400 } else { 600 }
}

pub fn generate_or_get_code(channel: &str, sender_id: &str) -> String {
    let mut data = load_store();
    for (code, info) in &data.pending {
        if info.channel == channel && info.sender_id == sender_id {
            return code.clone();
        }
    }
    let hex = uuid::Uuid::new_v4().simple().to_string().to_uppercase();
    let code = format!("{}-{}", &hex[..4], &hex[4..8]);
    let t = now_sec();
    data.pending.insert(
        code.clone(),
        PendingPairing {
            channel: channel.to_string(),
            sender_id: sender_id.to_string(),
            created_at: t,
            expires_at: t + lifetime(channel) as f64,
        },
    );
    save_store(&data);
    code
}

pub fn list_payload() -> Value {
    let data = load_store();
    let mut requests: Vec<Value> = data
        .pending
        .iter()
        .map(|(code, info)| {
            json!({
                "code": code,
                "channel": info.channel,
                "sender_id": info.sender_id,
                "created_at": info.created_at,
                "expires_at": info.expires_at,
            })
        })
        .collect();
    requests.sort_by(|a, b| {
        a.get("created_at")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .total_cmp(&b.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0))
    });
    json!({ "requests": requests })
}

/// Whether a waiting code was made for this very sender.
pub fn is_for(code: &str, channel: &str, sender_id: &str) -> bool {
    let clean = code.trim().to_uppercase();
    load_store().pending.get(&clean).is_some_and(|p| p.channel == channel && p.sender_id == sender_id)
}

pub fn approve_code(code: &str) -> Result<Value, (u16, String)> {
    let clean = code.trim().to_uppercase();
    let mut data = load_store();
    let info = data
        .pending
        .remove(&clean)
        .ok_or_else(|| (404, format!("Unknown or expired pairing code '{clean}'")))?;
    data.approved
        .entry(info.channel)
        .or_default()
        .insert(info.sender_id);
    save_store(&data);
    Ok(list_payload())
}

pub fn deny_code(code: &str) -> Result<Value, (u16, String)> {
    let clean = code.trim().to_uppercase();
    let mut data = load_store();
    if data.pending.remove(&clean).is_none() {
        return Err((404, format!("Unknown or expired pairing code '{clean}'")));
    }
    save_store(&data);
    Ok(list_payload())
}

/// Approved senders as (channel, sender id).
pub fn approved_list() -> Vec<(String, String)> {
    load_store()
        .approved
        .into_iter()
        .flat_map(|(ch, ids)| ids.into_iter().map(move |id| (ch.clone(), id)))
        .collect()
}

/// Removes an approved sender. Returns false if it was not approved.
pub fn revoke(channel: &str, sender_id: &str) -> bool {
    let mut data = load_store();
    let removed = data.approved.get_mut(channel).is_some_and(|ids| ids.remove(sender_id));
    if removed {
        data.approved.retain(|_, ids| !ids.is_empty());
        save_store(&data);
    }
    removed
}
