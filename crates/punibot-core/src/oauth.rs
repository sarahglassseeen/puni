//! Sign-in for subscription providers. Tokens live in `<data>/auth/`.
//!
//! - GitHub Copilot: device flow.
//! - OpenAI Codex (the ChatGPT backend that Codex CLI uses): browser PKCE on
//!   localhost:1455, or a device code when no browser can come back.
//! - ChatGPT plan through OpenAI's "Sign in with ChatGPT" for open-source
//!   apps: [`crate::oauth_chatgpt`].
//! - Aizen gateway: device pairing, [`crate::oauth_aizen`].
//!
//! Hardening follows the aizen CLI (github.com/talmetis-labs/aizen): one
//! refresh at a time with a re-read of the token file, a forced refresh and
//! a single retry after a 401, a callback listener that ignores stray
//! requests, and token files written atomically.
//!
//! xAI Grok's OAuth is not ported yet. Claude subscriptions and Google
//! (Gemini CLI, Antigravity) sign-ins are deliberately absent: their terms
//! forbid reusing them in other apps, so those are reached by running the
//! vendor's own CLI ([`crate::coding::cli_agents`]).

use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;

use crate::config::{data_dir, ResolvedModelRuntime};
use crate::providers::{ErrorKind, ProviderError};

const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
const COPILOT_BASE: &str = "https://api.githubcopilot.com";
const EDITOR_VERSION: &str = "vscode/1.99.0";
const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.26.0";
const USER_AGENT: &str = "punibot/0.5";

const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_ISSUER: &str = "https://auth.openai.com";
const CODEX_AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_TOKEN: &str = "https://auth.openai.com/oauth/token";
/// Codex's registered redirect; OpenAI refuses other ports for this client.
const CODEX_REDIRECT: &str = "http://localhost:1455/auth/callback";
const CODEX_DEVICE_REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
pub const CODEX_DEVICE_PAGE: &str = "https://auth.openai.com/codex/device";

fn token_path(name: &str) -> std::path::PathBuf {
    data_dir().join("auth").join(format!("{name}.json"))
}

pub fn load_token(name: &str) -> Option<Value> {
    let text = std::fs::read_to_string(token_path(name)).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Writes a token file atomically (temporary file, then rename).
pub(crate) fn save_token(name: &str, v: &Value) -> Result<(), String> {
    let p = token_path(name);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension(format!("json.tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(v).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn logout(name: &str) -> bool {
    *COPILOT_CACHE.lock().unwrap() = None;
    std::fs::remove_file(token_path(name)).is_ok()
}

/// Whether a stored sign-in exists for an OAuth provider.
pub fn signed_in(name: &str) -> bool {
    load_token(name).and_then(|v| v.get("access").and_then(Value::as_str).map(|s| !s.is_empty())).unwrap_or(false)
}

/// Who is signed in, for display ("me@x.com, plus"); never a secret.
pub fn account_label(name: &str) -> String {
    let Some(t) = load_token(name) else { return String::new() };
    let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let parts: Vec<String> = [s("email"), s("plan")].into_iter().filter(|x| !x.is_empty()).collect();
    parts.join(", ")
}

pub(crate) fn now_s() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) fn random_b64(n: usize) -> String {
    let mut buf = vec![0u8; n];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// PKCE verifier and its S256 challenge.
pub(crate) fn pkce() -> (String, String) {
    let verifier = random_b64(48);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
    (verifier, challenge)
}

/// Payload of a JWT, without checking the signature (only to read claims).
pub(crate) fn jwt_claims(token: &str) -> Value {
    token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// The browser's return to a loopback listener

/// Waits for the browser to come back to `path` on `listener` and returns the
/// connection (to answer once the code is exchanged) and the query. Other
/// paths get a 404 and requests without `code`/`error` (favicon, prefetch) a
/// waiting page, so they never end the sign-in.
pub(crate) async fn accept_callback(
    listener: &tokio::net::TcpListener,
    path: &str,
    deadline: tokio::time::Instant,
) -> Result<(tokio::net::TcpStream, HashMap<String, String>), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let (mut sock, _) = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| "Timed out waiting for the browser sign-in.".to_string())?
            .map_err(|e| e.to_string())?;
        // Read the request head (up to 16 KiB, 5 s per read).
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        while buf.len() < 16 * 1024 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match tokio::time::timeout(std::time::Duration::from_secs(5), sock.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        let head = String::from_utf8_lossy(&buf).to_string();
        let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
        let (p, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        if p != path {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        let params: HashMap<String, String> = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), urlencoding::decode(&v.replace('+', " ")).map(|c| c.into_owned()).unwrap_or_default()))
            .collect();
        if !params.contains_key("code") && !params.contains_key("error") {
            reply_page(&mut sock, None).await;
            continue;
        }
        return Ok((sock, params));
    }
}

/// Answers the browser with a fixed page (never echoing the query).
/// `None` is the "still waiting" page.
pub(crate) async fn reply_page(sock: &mut tokio::net::TcpStream, ok: Option<bool>) {
    use tokio::io::AsyncWriteExt;
    let (title, text) = match ok {
        Some(true) => ("PUNI: signed in", "You can close this tab and go back to PUNI."),
        Some(false) => ("PUNI: sign-in failed", "Go back to PUNI and try again."),
        None => ("PUNI", "Waiting for the sign-in to finish …"),
    };
    let body = format!("<!doctype html><html><head><meta charset='utf-8'><title>{title}</title></head><body style='font-family:system-ui,sans-serif;margin:3em'><h2>{title}</h2><p>{text}</p></body></html>");
    let _ = sock
        .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
        .await;
}

// ---------------------------------------------------------------------------
// GitHub Copilot

#[derive(Clone)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
}

impl std::fmt::Debug for DeviceCode {
    // The device code collects the token; keep it out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceCode").field("user_code", &self.user_code).field("verification_uri", &self.verification_uri).finish_non_exhaustive()
    }
}

pub async fn copilot_device_start(http: &reqwest::Client) -> Result<DeviceCode, String> {
    let v: Value = http
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .header("User-Agent", USER_AGENT)
        .form(&[("client_id", COPILOT_CLIENT_ID), ("scope", "read:user")])
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    if s("device_code").is_empty() {
        return Err(format!("GitHub did not start the sign-in: {v}"));
    }
    Ok(DeviceCode {
        device_code: s("device_code"),
        user_code: s("user_code"),
        verification_uri: if s("verification_uri").is_empty() { "https://github.com/login/device".into() } else { s("verification_uri") },
        interval: v.get("interval").and_then(Value::as_u64).unwrap_or(5).clamp(1, 60),
        expires_in: v.get("expires_in").and_then(Value::as_u64).unwrap_or(900).min(900),
    })
}

/// Polls until the user approves the device code, then stores the GitHub token.
/// Network hiccups are retried (the interval doubles, six in a row end it).
pub async fn copilot_device_finish(http: &reqwest::Client, dc: &DeviceCode) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(dc.expires_in);
    let mut interval = dc.interval;
    let mut transient = 0;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
        let res = http
            .post("https://github.com/login/oauth/access_token")
            .header("Accept", "application/json")
            .header("User-Agent", USER_AGENT)
            .form(&[
                ("client_id", COPILOT_CLIENT_ID),
                ("device_code", dc.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .await;
        let v: Value = match res {
            Ok(r) if r.status().is_success() => match r.json().await {
                Ok(v) => v,
                Err(_) => Value::Null,
            },
            Ok(r) if r.status().is_server_error() || r.status().as_u16() == 429 => Value::Null,
            Ok(r) => return Err(format!("GitHub sign-in failed: HTTP {}", r.status())),
            Err(_) => Value::Null,
        };
        if v.is_null() {
            transient += 1;
            if transient >= 6 {
                return Err("GitHub could not be reached. Check the connection and try again.".into());
            }
            interval = (interval * 2).min(60);
            continue;
        }
        transient = 0;
        if let Some(tok) = v.get("access_token").and_then(Value::as_str) {
            *COPILOT_CACHE.lock().unwrap() = None;
            return save_token("github_copilot", &json!({ "access": tok, "created_at": now_s() }));
        }
        match v.get("error").and_then(Value::as_str).unwrap_or("") {
            "authorization_pending" => {}
            "slow_down" => interval = v.get("interval").and_then(Value::as_u64).unwrap_or(interval + 5).clamp(interval + 1, 60),
            "expired_token" => return Err("The code expired. Start the sign-in again.".into()),
            "access_denied" => return Err("Sign-in was cancelled.".into()),
            other => return Err(format!("GitHub sign-in failed: {other}")),
        }
    }
    Err("The code expired. Start the sign-in again.".into())
}

/// (Copilot API token, API base, expires_at)
static COPILOT_CACHE: Mutex<Option<(String, String, i64)>> = Mutex::new(None);

async fn copilot_token(http: &reqwest::Client) -> Result<(String, String), ProviderError> {
    if let Some((t, b, exp)) = COPILOT_CACHE.lock().unwrap().clone() {
        if exp - 60 > now_s() {
            return Ok((t, b));
        }
    }
    let gh = load_token("github_copilot")
        .and_then(|v| v.get("access").and_then(Value::as_str).map(ToString::to_string))
        .ok_or_else(|| ProviderError::new(ErrorKind::NoApiKey, "GitHub Copilot is not signed in. Use /login copilot or Settings → Providers."))?;
    let resp = http
        .get(COPILOT_TOKEN_URL)
        .header("Authorization", format!("token {gh}"))
        .header("Accept", "application/json")
        .header("User-Agent", USER_AGENT)
        .header("Editor-Version", EDITOR_VERSION)
        .header("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION)
        .send()
        .await
        .map_err(|e| ProviderError::new(ErrorKind::Network, format!("Copilot token: {e}")))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(ProviderError::from_status(code, None, &format!("Copilot token exchange failed: {body}")));
    }
    let v: Value = resp.json().await.map_err(|e| ProviderError::new(ErrorKind::Server, e.to_string()))?;
    let token = v.get("token").and_then(Value::as_str).unwrap_or("").to_string();
    let base = v.pointer("/endpoints/api").and_then(Value::as_str).unwrap_or(COPILOT_BASE).trim_end_matches('/').to_string();
    let exp = v.get("expires_at").and_then(Value::as_i64).unwrap_or(now_s() + 1500);
    *COPILOT_CACHE.lock().unwrap() = Some((token.clone(), base.clone(), exp));
    Ok((token, base))
}

// ---------------------------------------------------------------------------
// OpenAI Codex (ChatGPT backend)

fn account_id(id_token: &str, access: &str) -> String {
    for t in [id_token, access] {
        if let Some(a) = jwt_claims(t).pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id").and_then(Value::as_str) {
            return a.to_string();
        }
    }
    String::new()
}

fn store_codex(v: &Value, old: Option<&Value>) -> Result<Value, String> {
    let access = v.get("access_token").and_then(Value::as_str).ok_or_else(|| format!("No access token in reply: {v}"))?;
    let keep = |k: &str| old.and_then(|o| o.get(k).and_then(Value::as_str)).unwrap_or("").to_string();
    let id_token = v.get("id_token").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| keep("id_token"));
    let mut acct = account_id(&id_token, access);
    if acct.is_empty() {
        acct = keep("account_id");
    }
    let claims = jwt_claims(&id_token);
    let email = claims.get("email").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| keep("email"));
    let plan = claims.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| keep("plan"));
    let expires_in = v.get("expires_in").and_then(|e| e.as_i64().or_else(|| e.as_str().and_then(|s| s.parse().ok())));
    // Without expires_in, trust the access token's own exp claim.
    let expires_at = expires_in.map(|e| now_s() + e).or_else(|| jwt_claims(access).get("exp").and_then(Value::as_i64)).unwrap_or(now_s() + 3600);
    let token = json!({
        "access": access,
        "refresh": v.get("refresh_token").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| keep("refresh")),
        "id_token": id_token,
        "expires_at": expires_at,
        "account_id": acct,
        "email": email,
        "plan": plan,
        "last_refresh": now_s(),
    });
    save_token("openai_codex", &token)?;
    Ok(token)
}

/// The sign-in URL plus the PKCE verifier and state to finish it with.
pub fn codex_authorize_url() -> (String, String, String) {
    let (verifier, challenge) = pkce();
    let state = random_b64(24);
    let url = format!(
        "{CODEX_AUTHORIZE}?response_type=code&client_id={CODEX_CLIENT_ID}&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&id_token_add_organizations=true&codex_cli_simplified_flow=true&state={state}&originator=punibot",
        urlencoding::encode(CODEX_REDIRECT),
        urlencoding::encode("openid profile email offline_access"),
    );
    (url, verifier, state)
}

/// Waits for the browser to come back to localhost:1455, then stores the tokens.
pub async fn codex_login(http: &reqwest::Client, open_url: impl FnOnce(&str)) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:1455")
        .await
        .map_err(|e| format!("Port 1455 is busy ({e}). Close other Codex sign-ins and try again, or use the device code sign-in (/login codex device)."))?;
    let (url, verifier, state) = codex_authorize_url();
    open_url(&url);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    let (mut sock, params) = accept_callback(&listener, "/auth/callback", deadline).await?;
    if params.get("state") != Some(&state) {
        reply_page(&mut sock, Some(false)).await;
        return Err("Sign-in state did not match; try again.".into());
    }
    let Some(code) = params.get("code") else {
        reply_page(&mut sock, Some(false)).await;
        return Err(params.get("error_description").or_else(|| params.get("error")).cloned().unwrap_or_else(|| "No code returned".into()));
    };
    let res = codex_exchange(http, code, &verifier, CODEX_REDIRECT).await;
    reply_page(&mut sock, Some(res.is_ok())).await;
    res
}

async fn codex_exchange(http: &reqwest::Client, code: &str, verifier: &str, redirect: &str) -> Result<(), String> {
    let resp = http
        .post(CODEX_TOKEN)
        .header("Accept", "application/json")
        .form(&[("grant_type", "authorization_code"), ("code", code), ("redirect_uri", redirect), ("client_id", CODEX_CLIENT_ID), ("code_verifier", verifier)])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!("The code exchange failed (HTTP {status}): {}", oauth_error_text(&v)));
    }
    store_codex(&v, None).map(|_| ())
}

fn oauth_error_text(v: &Value) -> String {
    for k in ["error_description", "message", "error"] {
        if let Some(s) = v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
        if let Some(s) = v.pointer(&format!("/error/{k}")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
    }
    v.to_string().chars().take(300).collect()
}

/// A Codex device-code sign-in in progress.
#[derive(Clone)]
pub struct CodexDevice {
    device_auth_id: String,
    pub user_code: String,
    pub verification_uri: String,
    interval: u64,
}

/// Starts a device-code sign-in (for when the browser cannot come back to
/// this computer). The ChatGPT account must allow device codes (ChatGPT →
/// Settings → Security).
pub async fn codex_device_start(http: &reqwest::Client) -> Result<CodexDevice, String> {
    let resp = http
        .post(format!("{CODEX_ISSUER}/api/accounts/deviceauth/usercode"))
        .json(&json!({ "client_id": CODEX_CLIENT_ID }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    let id = v.get("device_auth_id").and_then(Value::as_str).unwrap_or("");
    let code = v.get("user_code").or_else(|| v.get("usercode")).and_then(Value::as_str).unwrap_or("");
    if !status.is_success() || id.is_empty() || code.is_empty() {
        return Err(format!("OpenAI did not start a device sign-in (HTTP {status}): {}. Turn on device code sign-in in ChatGPT → Settings → Security, or use the browser sign-in.", oauth_error_text(&v)));
    }
    let interval = v.get("interval").and_then(|i| i.as_u64().or_else(|| i.as_str().and_then(|s| s.parse().ok()))).unwrap_or(5).clamp(1, 30);
    Ok(CodexDevice { device_auth_id: id.into(), user_code: code.into(), verification_uri: CODEX_DEVICE_PAGE.into(), interval })
}

/// Polls the device sign-in (up to 15 minutes), then exchanges and stores the tokens.
pub async fn codex_device_finish(http: &reqwest::Client, dc: &CodexDevice) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15 * 60);
    let mut transient = 0;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_secs(dc.interval)).await;
        let res = http
            .post(format!("{CODEX_ISSUER}/api/accounts/deviceauth/token"))
            .json(&json!({ "device_auth_id": dc.device_auth_id, "user_code": dc.user_code }))
            .send()
            .await;
        let r = match res {
            Ok(r) => r,
            Err(_) => {
                transient += 1;
                if transient >= 6 {
                    return Err("OpenAI could not be reached. Check the connection and try again.".into());
                }
                continue;
            }
        };
        transient = 0;
        match r.status().as_u16() {
            // Not approved yet.
            403 | 404 => continue,
            429 | 500..=599 => continue,
            200 => {
                let v: Value = r.json().await.map_err(|e| e.to_string())?;
                let code = v.get("authorization_code").and_then(Value::as_str).unwrap_or("");
                let verifier = v.get("code_verifier").and_then(Value::as_str).unwrap_or("");
                if code.is_empty() || verifier.is_empty() {
                    return Err("OpenAI approved the device but returned no code.".into());
                }
                return codex_exchange(http, code, verifier, CODEX_DEVICE_REDIRECT).await;
            }
            s => {
                let v: Value = r.json().await.unwrap_or(Value::Null);
                return Err(format!("Device sign-in failed (HTTP {s}): {}", oauth_error_text(&v)));
            }
        }
    }
    Err("The device code expired. Start the sign-in again.".into())
}

/// One refresh at a time across the app: with a rotating refresh token, a
/// second concurrent refresh would use a token that is already spent.
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Refresh errors that mean the sign-in is gone for good.
pub(crate) fn needs_reauth(body: &str) -> bool {
    ["invalid_grant", "refresh_token_expired", "refresh_token_reused", "refresh_token_invalidated", "invalid_refresh_token", "token_expired"].iter().any(|k| body.contains(k))
}

async fn codex_access(http: &reqwest::Client, force: bool) -> Result<(String, String), ProviderError> {
    let missing = || ProviderError::new(ErrorKind::NoApiKey, "OpenAI Codex is not signed in. Use /login codex or Settings → Providers.");
    let fresh = |tok: &Value| {
        let exp = tok.get("expires_at").and_then(Value::as_i64).unwrap_or(0);
        let access = tok.get("access").and_then(Value::as_str).unwrap_or("");
        (exp - 120 > now_s() && !access.is_empty()).then(|| (access.to_string(), tok.get("account_id").and_then(Value::as_str).unwrap_or("").to_string()))
    };
    let tok = load_token("openai_codex").ok_or_else(missing)?;
    if !force {
        if let Some(ok) = fresh(&tok) {
            return Ok(ok);
        }
    }
    let before = tok.get("access").and_then(Value::as_str).unwrap_or("").to_string();
    let _guard = REFRESH_LOCK.lock().await;
    // Another task may have refreshed while we waited.
    let tok = load_token("openai_codex").ok_or_else(missing)?;
    if tok.get("access").and_then(Value::as_str).unwrap_or("") != before {
        if let Some(ok) = fresh(&tok) {
            return Ok(ok);
        }
    }
    let refresh = tok.get("refresh").and_then(Value::as_str).unwrap_or("").to_string();
    if refresh.is_empty() {
        return Err(ProviderError::new(ErrorKind::Auth, "The ChatGPT sign-in expired. Use /login codex again."));
    }
    let resp = http
        .post(CODEX_TOKEN)
        .header("Accept", "application/json")
        .form(&[("client_id", CODEX_CLIENT_ID), ("grant_type", "refresh_token"), ("refresh_token", refresh.as_str()), ("scope", "openid profile email")])
        .send()
        .await
        .map_err(|e| ProviderError::new(ErrorKind::Network, e.to_string()))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if needs_reauth(&body) {
            return Err(ProviderError::new(ErrorKind::Auth, "The ChatGPT sign-in is no longer valid (it may have been used by another app). Use /login codex again."));
        }
        return Err(ProviderError::from_status(code, None, &format!("ChatGPT token refresh failed: {body}")));
    }
    let v: Value = resp.json().await.map_err(|e| ProviderError::new(ErrorKind::Server, e.to_string()))?;
    let t = store_codex(&v, Some(&tok)).map_err(|e| ProviderError::new(ErrorKind::Auth, e))?;
    Ok((t["access"].as_str().unwrap_or("").into(), t["account_id"].as_str().unwrap_or("").into()))
}

/// Fills in credentials, base URL and headers for OAuth providers. `force`
/// refreshes the token even if it looks valid (after a 401).
pub async fn prepare_runtime_with(http: &reqwest::Client, rt: &ResolvedModelRuntime, force: bool) -> Result<ResolvedModelRuntime, ProviderError> {
    let mut rt = rt.clone();
    match rt.backend.as_str() {
        "github_copilot" => {
            if force {
                *COPILOT_CACHE.lock().unwrap() = None;
            }
            let (token, base) = copilot_token(http).await?;
            rt.api_key = token;
            if rt.api_base.is_empty() || rt.api_base == COPILOT_BASE {
                rt.api_base = base;
            }
            for (k, v) in [("Editor-Version", EDITOR_VERSION), ("Editor-Plugin-Version", EDITOR_PLUGIN_VERSION), ("User-Agent", USER_AGENT), ("Copilot-Integration-Id", "vscode-chat")] {
                rt.extra_headers.entry(k.into()).or_insert_with(|| v.into());
            }
        }
        "openai_codex" => {
            let (access, account) = codex_access(http, force).await?;
            rt.api_key = access;
            for p in ["openai-codex/", "openai_codex/"] {
                if let Some(m) = rt.model.strip_prefix(p) {
                    rt.model = m.to_string();
                }
            }
            rt.extra_headers.insert("chatgpt-account-id".into(), account);
            rt.extra_headers.insert("OpenAI-Beta".into(), "responses=experimental".into());
            rt.extra_headers.insert("originator".into(), "punibot".into());
            rt.extra_headers.insert("accept".into(), "text/event-stream".into());
        }
        "chatgpt" => {
            rt.api_key = crate::oauth_chatgpt::access(http, force).await?;
            rt.api_base = crate::oauth_chatgpt::API_BASE.into();
            if let Some(m) = rt.model.strip_prefix("chatgpt/") {
                rt.model = m.to_string();
            }
        }
        "aizen" => {
            let (key, base) = crate::oauth_aizen::credentials()?;
            rt.api_key = key;
            if rt.api_base.is_empty() || rt.api_base == crate::oauth_aizen::DEFAULT_BASE {
                rt.api_base = base;
            }
            if let Some(m) = rt.model.strip_prefix("aizen/") {
                rt.model = m.to_string();
            }
        }
        other => {
            return Err(ProviderError::new(ErrorKind::Other, format!("Sign-in for '{other}' is not supported by punibot yet.")));
        }
    }
    Ok(rt)
}

pub async fn prepare_runtime(http: &reqwest::Client, rt: &ResolvedModelRuntime) -> Result<ResolvedModelRuntime, ProviderError> {
    prepare_runtime_with(http, rt, false).await
}

/// Copilot refuses a request with a picture in it, also one of an earlier
/// message, when its headers do not say so.
pub fn announce_pictures(rt: &mut ResolvedModelRuntime, messages: &[Value]) {
    const HEADER: &str = "Copilot-Vision-Request";
    // Who has set it by hand (`extraHeaders`) keeps it as it is: two would be sent.
    let set = rt.extra_headers.keys().any(|k| k.eq_ignore_ascii_case(HEADER));
    if rt.backend == "github_copilot" && !set && crate::context::has_pictures(messages) {
        rt.extra_headers.insert(HEADER.into(), "true".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_url_and_jwt_claims() {
        let (url, verifier, state) = codex_authorize_url();
        assert!(url.contains("code_challenge_method=S256") && url.contains(&state));
        assert!(verifier.len() >= 43);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc_1"}}"#);
        assert_eq!(account_id(&format!("h.{payload}.s"), ""), "acc_1");
    }

    #[test]
    fn reauth_errors_and_redacted_device_code() {
        assert!(needs_reauth(r#"{"error":"invalid_grant"}"#) && needs_reauth("refresh_token_reused") && !needs_reauth("server_error"));
        let dc = DeviceCode { device_code: "SECRET".into(), user_code: "AB-12".into(), verification_uri: "u".into(), interval: 5, expires_in: 900 };
        assert!(!format!("{dc:?}").contains("SECRET"));
    }

    #[tokio::test]
    async fn callback_listener_ignores_stray_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = tokio::spawn(async move {
            for path in ["/favicon.ico", "/auth/callback", "/auth/callback?code=abc&state=xy%20z"] {
                let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await.unwrap();
                let mut out = String::new();
                if path.contains("code=") {
                    break;
                }
                let _ = s.read_to_string(&mut out).await;
            }
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let (mut sock, params) = accept_callback(&listener, "/auth/callback", deadline).await.unwrap();
        assert_eq!(params.get("code").map(String::as_str), Some("abc"));
        assert_eq!(params.get("state").map(String::as_str), Some("xy z"));
        reply_page(&mut sock, Some(true)).await;
        client.await.unwrap();
    }

    /// A server that refuses, as Copilot does, a picture the headers say nothing
    /// of; here also the header when there is none.
    #[tokio::test]
    async fn copilot_is_told_of_pictures() {
        use crate::config::{resolve_model_runtime, Config, ProviderConfig};
        use crate::gemini_api::http::{bind, serve, Reply, Request};
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = |req: Request| async move {
            let told: Vec<&str> = req.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("copilot-vision-request")).map(|(_, v)| v.as_str()).collect();
            let picture = String::from_utf8_lossy(&req.body).contains("data:image/png");
            if told != vec!["true"; picture as usize] {
                return Reply::json(400, &json!({ "error": { "message": "missing required Copilot-Vision-Request header for vision requests", "code": "" } }));
            }
            let chunk = json!({ "choices": [{ "index": 0, "delta": { "content": "ok" }, "finish_reason": "stop" }] });
            Reply::bytes(200, "text/event-stream", format!("data: {chunk}\n\ndata: [DONE]\n\n").into_bytes())
        };
        tokio::spawn(serve(listener, 1 << 20, false, server, std::future::pending::<()>()));

        let mut cfg = Config::default();
        cfg.providers.insert("github_copilot".into(), ProviderConfig { api_base: Some(base.clone()), ..Default::default() });
        cfg.agents.defaults.provider = "github_copilot".into();
        cfg.agents.defaults.model = "gpt-4.1".into();
        let rt = resolve_model_runtime(&cfg, None);
        let mut blind = rt.clone();
        blind.supports_images = Some(false);
        let mut by_hand = rt.clone();
        by_hand.extra_headers.insert("copilot-vision-request".into(), "true".into());

        let url = "data:image/png;base64,AAAA".to_string();
        let words = json!({ "role": "user", "content": "hi" });
        let picture = json!({ "role": "user", "content": [{ "type": "text", "text": "what is this?" }, { "type": "image_url", "image_url": { "url": url } }] });
        let earlier = vec![picture.clone(), json!({ "role": "assistant", "content": "A cat." }), words.clone()];
        let shown = vec![
            words.clone(),
            json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read_file", "arguments": "{}" } }] }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "a.png" }),
            crate::context::image_message(&[("read_file".to_string(), url.clone())]),
        ];
        let cases = [("words", &rt, vec![words]), ("a picture", &rt, vec![picture.clone()]), ("an earlier one", &rt, earlier), ("one of a tool", &rt, shown), ("left out", &blind, vec![picture.clone()]), ("set by hand", &by_hand, vec![picture])];

        // Signed in: no request leaves this PC.
        *COPILOT_CACHE.lock().unwrap() = Some(("token".into(), base.clone(), now_s() + 3_600));
        let http = reqwest::Client::new();
        let mut got = Vec::new();
        for (what, rt, messages) in &cases {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let (_stop, stop_rx) = tokio::sync::watch::channel(false);
            let r = crate::providers::stream_chat(&http, rt, "", messages, &[], tx, stop_rx).await;
            got.push((*what, r.map(|r| r.content).map_err(|e| e.message)));
        }
        *COPILOT_CACHE.lock().unwrap() = None;
        for (what, r) in got {
            assert_eq!(r, Ok("ok".to_string()), "{what}");
        }
    }
}
