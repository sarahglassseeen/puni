//! The Aizen gateway (aizen.talmetis.com, an OpenAI-compatible endpoint sold
//! with Aizen plans): this computer is paired with a short code approved in
//! the browser, and the gateway hands back a key plus its endpoints. Port of
//! aizen's `llm/gateway.rs` device pairing (github.com/talmetis-labs/aizen,
//! Apache-2.0).
//!
//! `POST /v1/device/start` → `{device_code, user_code, verification_uri(_complete), interval, expires_in}`;
//! `POST /v1/device/token {device_code}` answers 200 with `status`
//! (`pending`/`slow_down`/`denied`/`expired`/`ready`); `GET /v1/gateway/config`
//! with the key gives the base URLs and the default model. Offline never signs
//! out: only an authoritative 401 drops the key.

use serde_json::{json, Value};
use std::time::Duration;

use crate::oauth::{load_token, now_s, save_token};
use crate::providers::{ErrorKind, ProviderError};

pub const DEFAULT_ROOT: &str = "https://aizen.talmetis.com";
pub const DEFAULT_BASE: &str = "https://aizen.talmetis.com/v1";
const NAME: &str = "aizen";

/// The gateway root: `AIZEN_GATEWAY_URL`, else aizen.talmetis.com.
pub fn root() -> String {
    std::env::var("AIZEN_GATEWAY_URL").ok().map(|s| s.trim().trim_end_matches('/').to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_ROOT.into())
}

fn agent() -> String {
    format!("PUNI/{}", env!("CARGO_PKG_VERSION"))
}

#[derive(Clone)]
pub struct Pairing {
    device_code: String,
    pub user_code: String,
    /// The page to open (with the code filled in when the gateway offers it).
    pub link: String,
    pub verification_uri: String,
    interval: u64,
    expires_in: u64,
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairing").field("user_code", &self.user_code).field("link", &self.link).finish_non_exhaustive()
    }
}

fn server_says(v: &Value, fallback: &str) -> String {
    for k in ["message", "error_description", "error", "detail"] {
        if let Some(s) = v.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return s.to_string();
        }
    }
    if v.is_null() {
        "the gateway answered with something that is not JSON (a proxy?)".into()
    } else {
        fallback.into()
    }
}

/// Asks the gateway for a pairing code.
pub async fn start(http: &reqwest::Client) -> Result<Pairing, String> {
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default();
    let resp = http
        .post(format!("{}/v1/device/start", root()))
        .header("User-Agent", agent())
        .timeout(Duration::from_secs(30))
        .json(&json!({ "name": host, "kind": "desktop" }))
        .send()
        .await
        .map_err(|e| format!("The Aizen gateway could not be reached: {e}"))?;
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if status == 429 {
        return Err("The Aizen gateway limits pairing requests (20 per hour); try again later.".into());
    }
    if status >= 400 {
        return Err(format!("The Aizen gateway refused the pairing (HTTP {status}): {}", server_says(&v, "no reason given")));
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    if s("device_code").is_empty() || s("verification_uri").is_empty() {
        return Err("The Aizen gateway did not return a pairing code.".into());
    }
    let link = if s("verification_uri_complete").is_empty() { s("verification_uri") } else { s("verification_uri_complete") };
    Ok(Pairing {
        device_code: s("device_code"),
        user_code: s("user_code"),
        link,
        verification_uri: s("verification_uri"),
        interval: v.get("interval").and_then(Value::as_u64).unwrap_or(5).clamp(1, 60),
        expires_in: v.get("expires_in").and_then(Value::as_u64).unwrap_or(600).clamp(60, 660),
    })
}

/// Waits for the approval, then stores the key and the gateway's endpoints.
/// Returns a short summary.
pub async fn finish(http: &reqwest::Client, p: &Pairing) -> Result<String, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(p.expires_in.min(660));
    let mut interval = p.interval;
    let mut transient = 0;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let res = http
            .post(format!("{}/v1/device/token", root()))
            .header("User-Agent", agent())
            .timeout(Duration::from_secs(30))
            .json(&json!({ "device_code": p.device_code }))
            .send()
            .await;
        let r = match res {
            Ok(r) => r,
            Err(_) => {
                transient += 1;
                if transient >= 6 {
                    return Err("The Aizen gateway stopped answering; try the pairing again.".into());
                }
                interval = (interval * 2).min(60);
                continue;
            }
        };
        let status = r.status().as_u16();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        match status {
            200 => {}
            404 | 410 => return Err("The pairing is no longer known to the gateway; start again.".into()),
            401 | 403 => return Err(format!("The gateway refused the pairing: {}", server_says(&v, "not allowed"))),
            429 | 500..=599 => {
                transient += 1;
                if transient >= 6 {
                    return Err("The Aizen gateway is busy; try the pairing again later.".into());
                }
                interval = (interval * 2).min(60);
                continue;
            }
            _ => return Err(format!("The gateway stopped the pairing (HTTP {status}): {}", server_says(&v, "no reason given"))),
        }
        transient = 0;
        if let Some(i) = v.get("interval").and_then(Value::as_u64) {
            interval = i.clamp(1, 60);
        }
        match v.get("status").and_then(Value::as_str).unwrap_or("") {
            "pending" | "authorization_pending" | "slow_down" => continue,
            "denied" | "access_denied" => return Err("The pairing was denied.".into()),
            "expired" | "expired_token" => return Err("The pairing code expired; start again.".into()),
            "ready" => {
                let token = v.get("token").or_else(|| v.get("key")).and_then(Value::as_str).unwrap_or("").to_string();
                if token.is_empty() {
                    return Err("The gateway approved the pairing but sent no key; start again.".into());
                }
                // The key is shown on the wire once: store it before anything else.
                let mut rec = json!({
                    "access": token,
                    "paired_at": now_s(),
                    "token_expires_at": v.get("expires_in").and_then(Value::as_i64).map(|e| now_s() + e),
                    "key_prefix": v.get("key_prefix").cloned().unwrap_or(Value::Null),
                    "device_id": v.get("device_id").cloned().unwrap_or(Value::Null),
                    "gateway": root(),
                });
                save_token(NAME, &rec)?;
                let cfg = v.get("gateway").cloned().filter(|g| g.is_object());
                let cfg = match cfg {
                    Some(c) => Some(c),
                    None => fetch_config(http, &token).await.ok(),
                };
                if let Some(c) = &cfg {
                    apply_config(&mut rec, c);
                    save_token(NAME, &rec)?;
                }
                let model = rec.get("default_model").and_then(Value::as_str).unwrap_or("");
                let email = rec.get("email").and_then(Value::as_str).unwrap_or("");
                return Ok(format!(
                    "This computer is paired with the Aizen gateway{}{}.",
                    if email.is_empty() { String::new() } else { format!(" as {email}") },
                    if model.is_empty() { String::new() } else { format!("; its default model is `{model}`") }
                ));
            }
            other => return Err(format!("Unexpected pairing state '{other}'.")),
        }
    }
    Err("The pairing code expired; start again.".into())
}

/// Reads `GET /v1/gateway/config` with the key.
pub async fn fetch_config(http: &reqwest::Client, token: &str) -> Result<Value, String> {
    let r = http.get(format!("{}/v1/gateway/config", root())).bearer_auth(token).header("User-Agent", agent()).timeout(Duration::from_secs(30)).send().await.map_err(|e| e.to_string())?;
    let status = r.status().as_u16();
    if status == 401 {
        // Authoritative: the key is gone.
        crate::oauth::logout(NAME);
        return Err("The Aizen gateway no longer accepts this computer's key; pair again.".into());
    }
    if status >= 400 {
        return Err(format!("HTTP {status}"));
    }
    r.json().await.map_err(|e| e.to_string())
}

fn apply_config(rec: &mut Value, c: &Value) {
    let base = c.get("base_url").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    // The stated endpoint first, then the env block, then one derived from base_url.
    let openai = c
        .pointer("/endpoints/openai_base_url")
        .or_else(|| c.pointer("/env/OPENAI_BASE_URL"))
        .and_then(Value::as_str)
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| if base.is_empty() { DEFAULT_BASE.into() } else if base.ends_with("/v1") { base.clone() } else { format!("{base}/v1") });
    let anthropic = c.pointer("/endpoints/anthropic_base_url").or_else(|| c.pointer("/env/ANTHROPIC_BASE_URL")).and_then(Value::as_str).unwrap_or("").to_string();
    rec["openai_base_url"] = json!(openai);
    rec["anthropic_base_url"] = json!(anthropic);
    rec["default_model"] = c.pointer("/models/default").cloned().unwrap_or(Value::Null);
    rec["loadout"] = c.pointer("/models/loadout").cloned().unwrap_or(json!([]));
    rec["plan"] = c.pointer("/karma/plan").cloned().unwrap_or(Value::Null);
    rec["email"] = c.pointer("/account/email").cloned().unwrap_or(Value::Null);
    rec["verified_at"] = json!(now_s());
}

/// Re-reads the gateway config (default model, endpoints) for a paired computer.
pub async fn refresh_config(http: &reqwest::Client) -> Result<(), String> {
    let mut rec = load_token(NAME).ok_or("Aizen is not paired.")?;
    let token = rec.get("access").and_then(Value::as_str).unwrap_or("").to_string();
    let c = fetch_config(http, &token).await?;
    apply_config(&mut rec, &c);
    save_token(NAME, &rec)
}

/// `(key, OpenAI base URL)` for a model call.
pub fn credentials() -> Result<(String, String), ProviderError> {
    let rec = load_token(NAME).ok_or_else(|| ProviderError::new(ErrorKind::NoApiKey, "Aizen is not paired. Use /login aizen or Settings → Providers → Aizen."))?;
    let key = rec.get("access").and_then(Value::as_str).unwrap_or("").to_string();
    if key.is_empty() {
        return Err(ProviderError::new(ErrorKind::NoApiKey, "Aizen is not paired. Use /login aizen."));
    }
    let base = rec.get("openai_base_url").and_then(Value::as_str).filter(|b| !b.is_empty()).map(str::to_string).unwrap_or_else(|| format!("{}/v1", root()));
    Ok((key, base))
}

/// The models the key may call (the plan's loadout and default), for pickers.
pub fn known_models() -> Vec<String> {
    let Some(rec) = load_token(NAME) else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    if let Some(d) = rec.get("default_model").and_then(Value::as_str) {
        out.push(d.to_string());
    }
    for m in rec.get("loadout").and_then(Value::as_array).into_iter().flatten() {
        if let Some(s) = m.as_str().or_else(|| m.get("model").and_then(Value::as_str)) {
            if !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Tells the gateway to drop this computer's key (best effort), then forgets it.
pub async fn logout(http: &reqwest::Client) {
    if let Some(rec) = load_token(NAME) {
        let token = rec.get("access").and_then(Value::as_str).unwrap_or("");
        // Only device tokens (JWTs) can be revoked this way.
        if token.starts_with("eyJ") {
            let _ = http.post(format!("{}/v1/device/logout", root())).bearer_auth(token).header("User-Agent", agent()).timeout(Duration::from_secs(15)).send().await;
        }
    }
    crate::oauth::logout(NAME);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_picks_stated_endpoints_first() {
        let mut rec = json!({});
        apply_config(&mut rec, &json!({
            "base_url": "https://gw.example",
            "endpoints": { "openai_base_url": "https://gw.example/v1/", "anthropic_base_url": "https://gw.example" },
            "models": { "default": "auto", "loadout": ["plan-a", { "model": "plan-b" }] },
            "account": { "email": "a@b.c" }
        }));
        assert_eq!(rec["openai_base_url"], "https://gw.example/v1");
        assert_eq!(rec["anthropic_base_url"], "https://gw.example");
        let mut rec2 = json!({});
        apply_config(&mut rec2, &json!({ "base_url": "https://gw.example" }));
        assert_eq!(rec2["openai_base_url"], "https://gw.example/v1");
        assert!(format!("{:?}", Pairing { device_code: "SECRET".into(), user_code: "AB".into(), link: "l".into(), verification_uri: "v".into(), interval: 5, expires_in: 60 }).contains("AB"));
        assert!(!format!("{:?}", Pairing { device_code: "SECRET".into(), user_code: "AB".into(), link: "l".into(), verification_uri: "v".into(), interval: 5, expires_in: 60 }).contains("SECRET"));
    }
}
