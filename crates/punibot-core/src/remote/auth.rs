//! Pairing codes, SHA-256 hashed bearer tokens, device persistence, and pair rate limiting.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::Utc;
#[allow(deprecated)]
use ring::constant_time::verify_slices_are_equal;

#[allow(deprecated)]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    verify_slices_are_equal(a, b).is_ok()
}
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::tls::{atomic_write, decode_hex_32, hex_lower, remote_dir, sha256_bytes};

pub const PAIRING_TTL_MS: i64 = 5 * 60 * 1000;
pub const MAX_PAIR_ATTEMPTS_PER_MIN: usize = 10;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const LAST_SEEN_PERSIST_INTERVAL_MS: i64 = 60 * 1000;
/// How long a list that could not be written waits for the next try.
pub(super) const WRITE_AGAIN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct PairingCode {
    pub code: String,
    pub uri: String,
    pub expires_at_ms: i64,
}

impl PairingCode {
    pub fn remaining_secs(&self) -> u64 {
        let rem = self.expires_at_ms - Utc::now().timestamp_millis();
        if rem <= 0 { 0 } else { ((rem + 999) / 1000) as u64 }
    }
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub model: String,
    pub last_ip: String,
    pub paired_at_ms: i64,
    pub last_seen_ms: i64,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeviceRecord {
    id: String,
    name: String,
    model: String,
    token_sha256: String,
    last_ip: String,
    paired_at_ms: i64,
    last_seen_ms: i64,
}

#[derive(Debug, Clone)]
struct ActiveCode {
    code: String,
    expires_at_ms: i64,
    used: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PairError {
    RateLimited,
    InvalidOrExpiredCode,
    Storage(String),
}

/// What became of taking a phone's access away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revocation {
    Done,
    /// It is locked out, but the file still names it: after a restart it would
    /// be let in again, unless a later try to write the file works.
    Unsaved,
    /// No such phone, or the list could not be read.
    Unknown,
}

struct Inner {
    /// Where the list lies, when not in PUNI's data folder (tests).
    file: Option<PathBuf>,
    loaded_path: Option<PathBuf>,
    devices: Vec<DeviceRecord>,
    /// The file says something else than `devices` since this try to write it.
    unsaved: Option<Instant>,
    last_persisted_seen: HashMap<String, i64>,
    active_code: Option<ActiveCode>,
    pair_attempts: HashMap<String, VecDeque<Instant>>,
}

pub struct AuthStore {
    inner: Mutex<Inner>,
}

impl Default for AuthStore {
    fn default() -> Self {
        Self::new()
    }
}

pub fn random_url_safe(byte_len: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; byte_len];
    let _ = rng.fill(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&buf)
}

fn devices_path() -> PathBuf {
    remote_dir().join("devices.json")
}

/// The paired phones. A file that cannot be read right now is no empty list:
/// all phones would be told that they are unpaired, and forget the PC.
fn load_records(path: &PathBuf) -> Result<Vec<DeviceRecord>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read devices.json: {e}")),
    };
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Ok(serde_json::from_slice(text).unwrap_or_else(|_| {
        // The next phone that is paired writes the file anew.
        let kept = path.with_file_name(format!("devices.broken-{}.json", Utc::now().format("%Y%m%d-%H%M%S")));
        let _ = fs::copy(path, kept);
        Vec::new()
    }))
}

fn save_records(path: &PathBuf, records: &[DeviceRecord]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(records).map_err(|e| format!("serialize devices.json: {e}"))?;
    atomic_write(path, &bytes).map_err(|e| format!("write devices.json: {e}"))
}

impl AuthStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                file: None,
                loaded_path: None,
                devices: Vec::new(),
                unsaved: None,
                last_persisted_seen: HashMap::new(),
                active_code: None,
                pair_attempts: HashMap::new(),
            }),
        }
    }

    fn ensure_loaded(inner: &mut Inner) -> Result<PathBuf, String> {
        let path = inner.file.clone().unwrap_or_else(devices_path);
        if inner.loaded_path.as_ref() != Some(&path) {
            inner.loaded_path = None;
            inner.unsaved = None;
            inner.devices = load_records(&path)?;
            inner.pair_attempts.clear();
            inner.last_persisted_seen.clear();
            for d in &inner.devices {
                inner.last_persisted_seen.insert(d.id.clone(), d.last_seen_ms);
            }
            inner.loaded_path = Some(path.clone());
        } else if inner.unsaved.is_some_and(|t| t.elapsed() >= WRITE_AGAIN) {
            let _ = Self::save(inner, &path);
        }
        Ok(path)
    }

    fn save(inner: &mut Inner, path: &PathBuf) -> Result<(), String> {
        let done = save_records(path, &inner.devices);
        inner.unsaved = done.is_err().then(Instant::now);
        done
    }

    /// Whether the file still says something else than what holds.
    pub fn is_unsaved(&self) -> bool {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).unsaved.is_some()
    }

    /// Another try to write what could not be written.
    pub fn save_again(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let (Some(_), Some(path)) = (inner.unsaved, inner.loaded_path.clone()) {
            let _ = Self::save(&mut inner, &path);
        }
    }

    /// Whether this phone is (still) paired.
    pub fn knows(&self, device_id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.devices.iter().any(|d| d.id == device_id)
    }

    /// Generates a new pairing code if none exists, or if the current one is used or expired.
    pub fn ensure_pairing_code(&self, uri_for_code: impl FnOnce(&str) -> String) -> PairingCode {
        let now_ms = Utc::now().timestamp_millis();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ac) = inner.active_code.as_ref() {
            if !ac.used && ac.expires_at_ms > now_ms {
                return PairingCode {
                    code: ac.code.clone(),
                    uri: uri_for_code(&ac.code),
                    expires_at_ms: ac.expires_at_ms,
                };
            }
        }
        Self::mint_code(&mut inner, now_ms, uri_for_code)
    }

    /// Whether there is a code a phone can still pair with.
    pub fn has_pairing_code(&self) -> bool {
        let now_ms = Utc::now().timestamp_millis();
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).active_code.as_ref().is_some_and(|ac| !ac.used && ac.expires_at_ms > now_ms)
    }

    /// Always replaces the current pairing code with a fresh single-use code.
    pub fn regenerate_pairing_code(&self, uri_for_code: impl FnOnce(&str) -> String) -> PairingCode {
        let now_ms = Utc::now().timestamp_millis();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::mint_code(&mut inner, now_ms, uri_for_code)
    }

    fn mint_code(inner: &mut Inner, now_ms: i64, uri_for_code: impl FnOnce(&str) -> String) -> PairingCode {
        // 24 random bytes -> 32 URL-safe base64 characters.
        let code = random_url_safe(24);
        let expires_at_ms = now_ms + PAIRING_TTL_MS;
        inner.active_code = Some(ActiveCode { code: code.clone(), expires_at_ms, used: false });
        PairingCode { code: code.clone(), uri: uri_for_code(&code), expires_at_ms }
    }

    pub fn clear_pairing_code(&self) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).active_code = None;
    }

    /// Attempts to pair a device with a one-time code, enforcing per-IP rate limiting.
    /// Returns `(device_id, raw_bearer_token)` on success.
    pub fn pair_device(
        &self,
        code: &str,
        device_name: &str,
        device_model: &str,
        peer_ip: &str,
    ) -> Result<(String, String), PairError> {
        self.pair_device_at(code, device_name, device_model, peer_ip, Utc::now().timestamp_millis(), Instant::now())
    }

    fn pair_device_at(
        &self,
        code: &str,
        device_name: &str,
        device_model: &str,
        peer_ip: &str,
        now_ms: i64,
        now_inst: Instant,
    ) -> Result<(String, String), PairError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let path = Self::ensure_loaded(&mut inner).map_err(PairError::Storage)?;

        // Enforce >10 attempts/min/IP sliding window.
        let ip_key = if peer_ip.trim().is_empty() { "unknown" } else { peer_ip.trim() };
        let queue = inner.pair_attempts.entry(ip_key.to_string()).or_default();
        while let Some(&front) = queue.front() {
            if now_inst.saturating_duration_since(front) >= RATE_WINDOW {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= MAX_PAIR_ATTEMPTS_PER_MIN {
            return Err(PairError::RateLimited);
        }
        queue.push_back(now_inst);

        let candidate = code.trim();
        let valid = match inner.active_code.as_mut() {
            Some(ac) if !ac.used && ac.expires_at_ms > now_ms && !candidate.is_empty() => {
                if ct_eq(ac.code.as_bytes(), candidate.as_bytes()) {
                    ac.used = true;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if !valid {
            return Err(PairError::InvalidOrExpiredCode);
        }

        let device_id = uuid::Uuid::new_v4().to_string();
        let raw_token = random_url_safe(32);
        let token_sha256 = hex_lower(&sha256_bytes(raw_token.as_bytes()));
        let clean_name = {
            let t = device_name.trim();
            if t.is_empty() { "Phone".to_string() } else { t.chars().take(80).collect() }
        };
        let clean_model = device_model.trim().chars().take(80).collect();

        inner.devices.push(DeviceRecord {
            id: device_id.clone(),
            name: clean_name,
            model: clean_model,
            token_sha256,
            last_ip: ip_key.to_string(),
            paired_at_ms: now_ms,
            last_seen_ms: now_ms,
        });
        inner.last_persisted_seen.insert(device_id.clone(), now_ms);
        if let Err(e) = Self::save(&mut inner, &path) {
            // Nobody gets this token: the phone may try again with the same code.
            inner.devices.pop();
            inner.last_persisted_seen.remove(&device_id);
            if let Some(ac) = inner.active_code.as_mut() {
                ac.used = false;
            }
            return Err(PairError::Storage(e));
        }
        Ok((device_id, raw_token))
    }

    /// Validates an `Authorization` header value (`Bearer <token>`) using constant-time
    /// comparison against stored SHA-256 token hashes. Updates `last_seen_ms`/`last_ip`.
    /// An error: the paired phones cannot be read right now, so nobody can be judged.
    pub fn verify_bearer_header(&self, auth_header: Option<&str>, peer_ip: &str) -> Result<Option<String>, String> {
        let token = auth_header
            .and_then(|h| h.trim().split_once(char::is_whitespace))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .unwrap_or_default();
        if token.is_empty() {
            return Ok(None);
        }
        self.verify_token(token, peer_ip)
    }

    pub fn verify_token(&self, token: &str, peer_ip: &str) -> Result<Option<String>, String> {
        let presented = sha256_bytes(token.as_bytes());
        let now_ms = Utc::now().timestamp_millis();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let path = Self::ensure_loaded(&mut inner)?;

        let mut matched_idx: Option<usize> = None;
        for (i, d) in inner.devices.iter().enumerate() {
            if let Some(stored) = decode_hex_32(&d.token_sha256) {
                if ct_eq(&stored, &presented) {
                    matched_idx = Some(i);
                }
            }
        }
        let Some(idx) = matched_idx else { return Ok(None) };
        let ip = peer_ip.trim();
        let mut persist = false;
        let id = {
            let dev = &mut inner.devices[idx];
            dev.last_seen_ms = now_ms;
            if !ip.is_empty() && dev.last_ip != ip {
                dev.last_ip = ip.to_string();
                persist = true;
            }
            dev.id.clone()
        };
        let prev_saved = inner.last_persisted_seen.get(&id).copied().unwrap_or(0);
        if persist || now_ms - prev_saved >= LAST_SEEN_PERSIST_INTERVAL_MS {
            inner.last_persisted_seen.insert(id.clone(), now_ms);
            let _ = Self::save(&mut inner, &path);
        }
        Ok(Some(id))
    }

    pub fn touch_device(&self, device_id: &str, peer_ip: &str) {
        let now_ms = Utc::now().timestamp_millis();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(path) = Self::ensure_loaded(&mut inner) else { return };
        let mut persist = false;
        if let Some(dev) = inner.devices.iter_mut().find(|d| d.id == device_id) {
            dev.last_seen_ms = now_ms;
            let ip = peer_ip.trim();
            if !ip.is_empty() && dev.last_ip != ip {
                dev.last_ip = ip.to_string();
                persist = true;
            }
        } else {
            return;
        }
        let prev = inner.last_persisted_seen.get(device_id).copied().unwrap_or(0);
        if persist || now_ms - prev >= LAST_SEEN_PERSIST_INTERVAL_MS {
            inner.last_persisted_seen.insert(device_id.to_string(), now_ms);
            let _ = Self::save(&mut inner, &path);
        }
    }

    pub fn list_devices(&self, online_ids: &[String]) -> Vec<DeviceInfo> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let _ = Self::ensure_loaded(&mut inner);
        let mut out: Vec<DeviceInfo> = inner
            .devices
            .iter()
            .map(|d| DeviceInfo {
                id: d.id.clone(),
                name: d.name.clone(),
                model: d.model.clone(),
                last_ip: d.last_ip.clone(),
                paired_at_ms: d.paired_at_ms,
                last_seen_ms: d.last_seen_ms,
                online: online_ids.iter().any(|id| id == &d.id),
            })
            .collect();
        out.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms)));
        out
    }

    pub fn revoke_device(&self, id: &str) -> Revocation {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(path) = Self::ensure_loaded(&mut inner) else { return Revocation::Unknown };
        let before = inner.devices.len();
        inner.devices.retain(|d| d.id != id);
        inner.last_persisted_seen.remove(id);
        if inner.devices.len() == before {
            return Revocation::Unknown;
        }
        match Self::save(&mut inner, &path) {
            Ok(()) => Revocation::Done,
            Err(_) => Revocation::Unsaved,
        }
    }

    pub fn clear_all_devices(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // (Nobody has to know who was in the list to empty it.)
        let path = Self::ensure_loaded(&mut inner).unwrap_or_else(|_| inner.file.clone().unwrap_or_else(devices_path));
        inner.loaded_path = Some(path.clone());
        inner.devices.clear();
        inner.last_persisted_seen.clear();
        inner.active_code = None;
        Self::save(&mut inner, &path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("puni-auth-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        tmp
    }

    fn store_in(folder: &std::path::Path) -> AuthStore {
        let store = AuthStore::new();
        store.inner.lock().unwrap().file = Some(folder.join("devices.json"));
        store
    }

    fn pair(store: &AuthStore) -> (String, String) {
        let code = store.regenerate_pairing_code(|c| c.to_string());
        store.pair_device(&code.code, "My Phone", "Pixel 9", "10.0.0.2").unwrap()
    }

    #[test]
    fn a_list_that_cannot_be_read_unpairs_nobody() {
        let tmp = folder();
        let file = tmp.join("devices.json");
        let (id, token) = pair(&store_in(&tmp));

        // PUNI starts again while something is in the way of the file.
        let store = store_in(&tmp);
        std::fs::rename(&file, tmp.join("away.json")).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(store.verify_token(&token, "10.0.0.2").is_err());
        assert_eq!(store.revoke_device(&id), Revocation::Unknown);
        let code = store.regenerate_pairing_code(|c| c.to_string());
        assert!(matches!(store.pair_device(&code.code, "Other", "", "10.0.0.3"), Err(PairError::Storage(_))));

        // It is gone: the phone is known, and the code still good.
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(tmp.join("away.json"), &file).unwrap();
        assert_eq!(store.verify_token(&token, "10.0.0.2"), Ok(Some(id)));
        assert!(store.pair_device(&code.code, "Other", "", "10.0.0.3").is_ok());
        assert_eq!(store.list_devices(&[]).len(), 2);

        // One with an error in it is kept beside the new one.
        std::fs::write(&file, "[{ \"id\": ").unwrap();
        let store = store_in(&tmp);
        assert_eq!(store.verify_token(&token, "10.0.0.2"), Ok(None));
        let kept = std::fs::read_dir(&tmp).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("devices.broken-")).unwrap();
        assert_eq!(std::fs::read_to_string(kept.path()).unwrap(), "[{ \"id\": ");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_revocation_that_is_not_saved_is_said_and_tried_again() {
        let tmp = folder();
        let file = tmp.join("devices.json");
        let store = store_in(&tmp);
        let (id, token) = pair(&store);
        let old = std::fs::read(&file).unwrap();

        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(store.revoke_device(&id), Revocation::Unsaved);
        assert!(!store.knows(&id));
        assert_eq!(store.verify_token(&token, "10.0.0.2"), Ok(None));
        assert_eq!(store.revoke_device(&id), Revocation::Unknown);

        // The file can be written again; it still names the phone.
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, old).unwrap();
        assert!(store.is_unsaved());
        store.save_again();
        assert!(!store.is_unsaved());
        assert_eq!(store_in(&tmp).verify_token(&token, "10.0.0.2"), Ok(None));

        // A phone that could not be written down is not paired.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let code = store.regenerate_pairing_code(|c| c.to_string());
        assert!(matches!(store.pair_device(&code.code, "Other", "", "10.0.0.3"), Err(PairError::Storage(_))));
        assert!(store.list_devices(&[]).is_empty());
        std::fs::remove_dir(&file).unwrap();
        assert!(store.pair_device(&code.code, "Other", "", "10.0.0.3").is_ok());
        assert_eq!(store.clear_all_devices(), Ok(()));
        assert!(store_in(&tmp).list_devices(&[]).is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pairing_code_respects_ttl_single_use_and_rate_limit() {
        let tmp = folder();
        let store = store_in(&tmp);
        let code = store.ensure_pairing_code(|c| format!("puni://pair?c={c}"));
        assert_eq!(code.code.len(), 32);

        // Expired code is rejected.
        let expired_at = code.expires_at_ms + 1;
        assert_eq!(
            store.pair_device_at(&code.code, "Phone", "Pixel", "10.0.0.1", expired_at, Instant::now()),
            Err(PairError::InvalidOrExpiredCode)
        );

        // Valid code succeeds once, fails on reuse.
        let now = Utc::now().timestamp_millis();
        let t0 = Instant::now();
        let (dev_id, token) = store.pair_device_at(&code.code, "My Phone", "Pixel 9", "10.0.0.2", now, t0).unwrap();
        assert!(!dev_id.is_empty() && !token.is_empty());
        assert_eq!(store.verify_bearer_header(Some(&format!("Bearer {token}")), "10.0.0.2"), Ok(Some(dev_id.clone())));
        assert_eq!(store.verify_bearer_header(Some("Bearer wrong"), "10.0.0.2"), Ok(None));
        assert_eq!(
            store.pair_device_at(&code.code, "Other", "Model", "10.0.0.2", now, t0),
            Err(PairError::InvalidOrExpiredCode)
        );

        // Rate limit triggers after 10 attempts within 60 seconds from the same IP.
        let mut rate_limited = false;
        for _ in 0..12 {
            if store.pair_device_at("bad", "X", "Y", "10.0.0.9", now, t0) == Err(PairError::RateLimited) {
                rate_limited = true;
                break;
            }
        }
        assert!(rate_limited);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
