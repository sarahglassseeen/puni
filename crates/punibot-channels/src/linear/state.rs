//! Linear state in `<data>/linear/state.json`: workspace installations
//! (OAuth tokens), per-member access choices, and the webhook queue with
//! delivery receipts, so an acknowledged webhook is processed once even
//! across restarts. (nanobot keeps the same tables in SQLite.)

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const RECEIPT_TTL: f64 = 30.0 * 86400.0;
const MAX_ATTEMPTS: u32 = 10;

pub fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Installation {
    pub organization_id: String,
    pub oauth_client_id: String,
    pub app_user_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: f64,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub organization_name: String,
    /// When the grant was made (revocations older than this are ignored).
    #[serde(default)]
    pub authorized_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Queued {
    pub delivery_id: String,
    pub payload: Value,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub next_attempt_at: f64,
    #[serde(default)]
    pub processing: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    installations: BTreeMap<String, Installation>,
    /// `client \n org \n user` → allowed.
    #[serde(default)]
    member_access: BTreeMap<String, bool>,
    #[serde(default)]
    receipts: BTreeMap<String, f64>,
    #[serde(default)]
    events: Vec<Queued>,
}

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_path() -> PathBuf {
        punibot_core::config::data_dir().join("linear").join("state.json")
    }

    fn load(&self) -> Data {
        let raw = std::fs::read(&self.path).unwrap_or_default();
        let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
        serde_json::from_slice(raw).unwrap_or_default()
    }

    fn save(&self, d: &Data) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(d).unwrap_or_default()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })
    }

    /// Run `f` on the data under the lock; saves when `f` says it changed.
    fn with<T>(&self, f: impl FnOnce(&mut Data) -> (T, bool)) -> Result<T, String> {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut d = self.load();
        let (out, changed) = f(&mut d);
        if changed {
            self.save(&d)?;
        }
        Ok(out)
    }

    fn read<T>(&self, f: impl FnOnce(&Data) -> T) -> T {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        f(&self.load())
    }

    pub fn has_installations(&self, client_id: &str) -> bool {
        self.read(|d| d.installations.values().any(|i| i.oauth_client_id == client_id))
    }

    pub fn installation(&self, org: &str) -> Option<Installation> {
        self.read(|d| d.installations.get(org).cloned())
    }

    pub fn list_installations(&self, client_id: &str) -> Vec<Installation> {
        self.read(|d| d.installations.values().filter(|i| i.oauth_client_id == client_id).cloned().collect())
    }

    /// Insert or replace a workspace grant. A new authorization (or another
    /// app) resets `authorized_at`.
    pub fn save_installation(&self, mut inst: Installation, reauthorize: bool) -> Result<(), String> {
        self.with(|d| {
            let keep = d.installations.get(&inst.organization_id).filter(|old| !reauthorize && old.oauth_client_id == inst.oauth_client_id).map(|old| old.authorized_at);
            inst.authorized_at = keep.unwrap_or_else(now);
            d.installations.insert(inst.organization_id.clone(), inst);
            ((), true)
        })
    }

    /// Store rotated tokens only if the grant read before the request is
    /// still the current one.
    pub fn refresh_installation(&self, prev: &Installation, new: &Installation) -> Result<bool, String> {
        self.with(|d| match d.installations.get_mut(&prev.organization_id) {
            Some(cur) if cur == prev => {
                cur.access_token = new.access_token.clone();
                cur.refresh_token = new.refresh_token.clone();
                cur.expires_at = new.expires_at;
                cur.scope = new.scope.clone();
                (true, true)
            }
            _ => (false, false),
        })
    }

    /// Remove a grant, ignoring revocations older than the current grant or
    /// for another app.
    pub fn delete_installation(&self, org: &str, client_id: Option<&str>, revoked_at: Option<f64>) -> Result<bool, String> {
        self.with(|d| {
            let Some(cur) = d.installations.get(org) else { return (false, false) };
            if client_id.is_some_and(|c| c != cur.oauth_client_id) || revoked_at.is_some_and(|t| t < cur.authorized_at) {
                return (false, false);
            }
            let prefix = format!("{}\n{org}\n", cur.oauth_client_id);
            d.member_access.retain(|k, _| !k.starts_with(&prefix));
            d.installations.remove(org);
            (true, true)
        })
    }

    pub fn member_access(&self, client_id: &str, org: &str, user: &str) -> Option<bool> {
        self.read(|d| d.member_access.get(&format!("{client_id}\n{org}\n{user}")).copied())
    }

    pub fn set_member_access(&self, client_id: &str, org: &str, user: &str, allowed: bool) -> Result<(), String> {
        self.with(|d| {
            d.member_access.insert(format!("{client_id}\n{org}\n{user}"), allowed);
            ((), true)
        })
    }

    /// Queue a verified webhook. `Ok(false)`: already received.
    pub fn enqueue_webhook(&self, delivery_id: &str, payload: Value) -> Result<bool, String> {
        self.with(|d| {
            let t = now();
            d.receipts.retain(|_, at| *at >= t - RECEIPT_TTL);
            if d.receipts.contains_key(delivery_id) {
                return (false, false);
            }
            d.receipts.insert(delivery_id.to_string(), t);
            d.events.push(Queued { delivery_id: delivery_id.to_string(), payload, attempts: 0, next_attempt_at: 0.0, processing: false, last_error: None });
            (true, true)
        })
    }

    /// Take due events (marked as processing).
    pub fn claim_webhooks(&self, limit: usize) -> Vec<Queued> {
        let t = now();
        self.with(|d| {
            let mut out = Vec::new();
            for e in d.events.iter_mut().filter(|e| !e.processing && e.next_attempt_at <= t).take(limit) {
                e.processing = true;
                out.push(e.clone());
            }
            let changed = !out.is_empty();
            (out, changed)
        })
        .unwrap_or_default()
    }

    pub fn complete_webhook(&self, delivery_id: &str) {
        let _ = self.with(|d| {
            d.events.retain(|e| e.delivery_id != delivery_id);
            ((), true)
        });
    }

    /// Try again later (2^n s up to 5 min, or what Linear asked for); drop
    /// after 10 attempts.
    pub fn retry_webhook(&self, delivery_id: &str, error: &str, retry_after: Option<f64>) {
        let _ = self.with(|d| {
            if let Some(e) = d.events.iter_mut().find(|e| e.delivery_id == delivery_id) {
                e.attempts += 1;
                e.processing = false;
                e.last_error = Some(error.chars().take(2000).collect());
                let delay = 2f64.powi(e.attempts as i32).min(300.0).max(retry_after.unwrap_or(0.0).min(86400.0));
                e.next_attempt_at = now() + delay;
            }
            d.events.retain(|e| {
                let keep = e.attempts < MAX_ATTEMPTS;
                if !keep {
                    eprintln!("linear: giving up on webhook {}: {}", e.delivery_id, e.last_error.as_deref().unwrap_or(""));
                }
                keep
            });
            ((), true)
        });
    }

    /// After a crash: events that were being processed become due again.
    pub fn recover_processing(&self) {
        let _ = self.with(|d| {
            let mut changed = false;
            for e in d.events.iter_mut().filter(|e| e.processing) {
                e.processing = false;
                changed = true;
            }
            ((), changed)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> Store {
        Store::new(std::env::temp_dir().join(format!("punibot-linear-state-{}", uuid::Uuid::new_v4().simple())).join("state.json"))
    }

    fn inst() -> Installation {
        Installation {
            organization_id: "org-1".into(),
            oauth_client_id: "client-id".into(),
            app_user_id: "app-user-1".into(),
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_at: now() + 3600.0,
            scope: vec!["read".into(), "write".into(), "app:mentionable".into(), "app:assignable".into()],
            organization_name: "Example".into(),
            authorized_at: 0.0,
        }
    }

    #[test]
    fn installations_persist_and_webhooks_are_deduplicated() {
        let s = store();
        s.save_installation(inst(), false).unwrap();
        assert!(s.has_installations("client-id"));
        assert!(!s.has_installations("other"));
        assert_eq!(s.installation("org-1").unwrap().app_user_id, "app-user-1");
        assert!(s.enqueue_webhook("d1", json!({ "a": 1 })).unwrap());
        assert!(!s.enqueue_webhook("d1", json!({ "a": 1 })).unwrap());
        let claimed = s.claim_webhooks(20);
        assert_eq!(claimed.len(), 1);
        assert!(s.claim_webhooks(20).is_empty(), "claimed events are not handed out twice");
        s.recover_processing();
        assert_eq!(s.claim_webhooks(20).len(), 1);
        s.retry_webhook("d1", "boom", None);
        assert!(s.claim_webhooks(20).is_empty(), "retry waits");
        s.complete_webhook("d1");
        assert!(!s.enqueue_webhook("d1", json!({})).unwrap(), "receipt kept after completion");
    }

    #[test]
    fn revocation_respects_grant_time_and_app() {
        let s = store();
        s.save_installation(inst(), true).unwrap();
        let granted = s.installation("org-1").unwrap().authorized_at;
        assert!(!s.delete_installation("org-1", Some("client-id"), Some(granted - 100.0)).unwrap(), "older revocation ignored");
        assert!(!s.delete_installation("org-1", Some("other-app"), Some(granted + 1.0)).unwrap(), "other app ignored");
        s.set_member_access("client-id", "org-1", "u1", false).unwrap();
        assert!(s.delete_installation("org-1", Some("client-id"), Some(granted + 1.0)).unwrap());
        assert!(s.installation("org-1").is_none());
        assert_eq!(s.member_access("client-id", "org-1", "u1"), None);
    }

    #[test]
    fn refresh_only_rotates_the_grant_it_read() {
        let s = store();
        s.save_installation(inst(), true).unwrap();
        let prev = s.installation("org-1").unwrap();
        let mut new = prev.clone();
        new.access_token = "access-2".into();
        new.refresh_token = "refresh-2".into();
        assert!(s.refresh_installation(&prev, &new).unwrap());
        assert!(!s.refresh_installation(&prev, &new).unwrap(), "stale read is refused");
        assert_eq!(s.installation("org-1").unwrap().access_token, "access-2");
    }
}
