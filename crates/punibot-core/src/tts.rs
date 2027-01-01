//! Spoken replies: ElevenLabs text to speech.
//!
//! Two ways in (`tts.auth` in config.json):
//! - `"web"`: the user's own elevenlabs.io sign-in, the way the user's
//!   `eleven_tts.py` does it. Its Firebase refresh token (imported from that
//!   script or its `eleven_auth.json`, or pasted) lives in
//!   `<data>/auth/elevenlabs.json`; it is traded for a one-hour ID token at
//!   securetoken.googleapis.com (cached in the same file), which the web app's
//!   `/v1/text-to-dialogue/stream` accepts as a Bearer token.
//! - `"apiKey"`: the public API with an `xi-api-key` (`/v1/text-to-speech/{voice}/stream`).
//!
//! Playback asks for 24 kHz mono 16-bit PCM (`pcm_24000`), which needs no
//! decoder; files are MP3. [`Splitter`] turns a streamed markdown answer into
//! short spoken chunks, so the first sentence plays while the rest is written.

use crate::config::{data_dir, media_dir, Config, TtsConfig};
use crate::state::WorkspaceScope;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Sample rate of the PCM audio [`synthesize`] returns for [`Format::Pcm`].
pub const SAMPLE_RATE: u32 = 24_000;
const WEB_API: &str = "https://api.us.elevenlabs.io";
const PUBLIC_API: &str = "https://api.elevenlabs.io";
const TOKEN_URL: &str = "https://securetoken.googleapis.com/v1/token";
/// elevenlabs.io's Firebase web key (public: the site's own scripts carry it;
/// Google only takes it with the site's Origin and Referer).
const FIREBASE_WEB_KEY: &str = "AIzaSyBSsRE_1Os04-bxpd5JTLIniy3UK4OqKys";
const SITE: &str = "https://elevenlabs.io";
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";
const AUTH_FILE: &str = "elevenlabs";
/// "Sarah", a premade multilingual voice every account has.
pub const DEFAULT_VOICE: &str = "EXAVITQu4vr4xnSDxMaL";
pub const DEFAULT_WEB_MODEL: &str = "eleven_v4";
pub const DEFAULT_API_MODEL: &str = "eleven_flash_v2_5";
/// Scribe, ElevenLabs' speech to text.
pub const DEFAULT_STT_MODEL: &str = "scribe_v2";
/// Used when the account is refused the default model.
const FALLBACK_STT_MODEL: &str = "scribe_v1";
/// Longest text the `text_to_speech` tool sends in one call.
const TOOL_MAX_CHARS: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// 24 kHz mono signed 16-bit little-endian samples.
    Pcm,
    /// MP3, 44.1 kHz 128 kb/s.
    Mp3,
}

impl Format {
    fn query(self) -> &'static str {
        match self {
            Format::Pcm => "pcm_24000",
            Format::Mp3 => "mp3_44100_128",
        }
    }
}

// ---------------------------------------------------------------------------
// Web sessions: one or more elevenlabs.io sign-ins
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct WebAuth {
    /// Stable id of this session (from the refresh token it was added with).
    id: String,
    refresh_token: String,
    firebase_api_key: String,
    id_token: String,
    /// Unix seconds.
    expires_at: u64,
    user_id: String,
    /// The account's email, read from its ID token (for display).
    email: String,
    /// The voice and model the imported script used (defaults when config.json has none).
    voice_id: String,
    model_id: String,
    /// Where the token came from, for display.
    source: String,
    /// The character quota ran out: other sessions go first until then (unix seconds).
    exhausted_until: u64,
    /// The sign-in was refused: other sessions go first until it is imported again.
    expired: bool,
}

/// `<data>/auth/elevenlabs.json`. The first build stored one session as the whole file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct WebStore {
    sessions: Vec<WebAuth>,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn session_id(refresh_token: &str) -> String {
    format!("{:012x}", fnv64(&[refresh_token]) & 0xffff_ffff_ffff)
}

fn store_path() -> PathBuf {
    data_dir().join("auth").join(format!("{AUTH_FILE}.json"))
}

fn read_store_file() -> WebStore {
    let Some(v) = crate::oauth::load_token(AUTH_FILE) else { return WebStore::default() };
    let mut store = if v.get("sessions").is_some() {
        serde_json::from_value::<WebStore>(v).unwrap_or_default()
    } else {
        WebStore { sessions: serde_json::from_value::<WebAuth>(v).ok().into_iter().collect() }
    };
    store.sessions.retain(|a| !a.refresh_token.trim().is_empty());
    for a in &mut store.sessions {
        if a.id.is_empty() {
            a.id = session_id(&a.refresh_token);
        }
    }
    store
}

/// The stored sessions, kept for two seconds: Settings and the chat ask for the
/// voice and model every frame while the mascot animates.
static STORE_CACHE: std::sync::Mutex<Option<(std::time::Instant, WebStore)>> = std::sync::Mutex::new(None);
/// One read-modify-write of the session file at a time (parallel requests mark sessions).
static STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn load_store() -> WebStore {
    if let Some((at, s)) = STORE_CACHE.lock().unwrap().as_ref() {
        if at.elapsed() < std::time::Duration::from_secs(2) {
            return s.clone();
        }
    }
    let s = read_store_file();
    *STORE_CACHE.lock().unwrap() = Some((std::time::Instant::now(), s.clone()));
    s
}

fn update_store<R>(f: impl FnOnce(&mut WebStore) -> R) -> Result<R, String> {
    let _guard = STORE_LOCK.lock().unwrap();
    let mut store = read_store_file();
    let r = f(&mut store);
    let res = if store.sessions.is_empty() {
        match std::fs::remove_file(store_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    } else {
        crate::oauth::save_token(AUTH_FILE, &serde_json::to_value(&store).unwrap_or_default())
    };
    *STORE_CACHE.lock().unwrap() = None;
    res.map(|_| r)
}

/// One stored ElevenLabs session, for display.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    /// The account's email when known, else where it came from.
    pub label: String,
    pub source: String,
    /// Unix seconds until which its quota is used up (0: fine).
    pub exhausted_until: u64,
    /// Its sign-in was refused.
    pub expired: bool,
}

fn info(a: &WebAuth) -> SessionInfo {
    let label = if !a.email.is_empty() {
        a.email.clone()
    } else if !a.user_id.is_empty() {
        format!("{} ({})", a.source, &a.user_id[..a.user_id.len().min(8)])
    } else {
        a.source.clone()
    };
    SessionInfo { id: a.id.clone(), label, source: a.source.clone(), exhausted_until: a.exhausted_until, expired: a.expired }
}

/// The stored web sessions, in the order they were added.
pub fn web_sessions() -> Vec<SessionInfo> {
    load_store().sessions.iter().map(info).collect()
}

/// Whether a web session is stored.
pub fn web_signed_in() -> bool {
    !load_store().sessions.is_empty()
}

/// Removes every web session.
pub fn web_sign_out() -> bool {
    ID_TOKENS.lock().unwrap().clear();
    update_store(|s| {
        let had = !s.sessions.is_empty();
        s.sessions.clear();
        had
    })
    .unwrap_or(false)
}

/// Removes one web session.
pub fn remove_web_session(id: &str) -> bool {
    ID_TOKENS.lock().unwrap().remove(id);
    update_store(|s| {
        let before = s.sessions.len();
        s.sessions.retain(|a| a.id != id);
        before != s.sessions.len()
    })
    .unwrap_or(false)
}

/// What [`import_web_session`] found besides the token.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Imported {
    pub voice_id: String,
    pub model_id: String,
    pub source: String,
    /// A new session (not one already stored with the same token).
    pub added: bool,
    /// Sessions stored now.
    pub sessions: usize,
}

/// Reads `key = "value"` / `"key": "value"` pairs from a script or JSON file.
fn scan_pairs(text: &str) -> std::collections::HashMap<String, String> {
    let re = regex::Regex::new(r#"["']?(refresh_token|refreshToken|firebase_api_key|firebaseApiKey|voice_id|voiceId|model_id|modelId)["']?\s*[:=]\s*["']([^"'\s]+)["']"#).unwrap();
    let mut out = std::collections::HashMap::new();
    for c in re.captures_iter(text) {
        let key = match &c[1] {
            "refreshToken" => "refresh_token",
            "firebaseApiKey" => "firebase_api_key",
            "voiceId" => "voice_id",
            "modelId" => "model_id",
            k => k,
        };
        // The first value wins: a script's embedded config comes before any later use.
        out.entry(key.to_string()).or_insert_with(|| c[2].to_string());
    }
    out
}

/// Adds a session, or refreshes the stored one with the same token. Returns (added, count).
fn add_session(a: WebAuth) -> Result<(bool, usize), String> {
    let r = update_store(|s| {
        if let Some(e) = s.sessions.iter_mut().find(|x| x.refresh_token == a.refresh_token) {
            e.firebase_api_key = a.firebase_api_key.clone();
            if !a.voice_id.is_empty() {
                e.voice_id = a.voice_id.clone();
            }
            if !a.model_id.is_empty() {
                e.model_id = a.model_id.clone();
            }
            e.source = a.source.clone();
            e.expired = false;
            e.exhausted_until = 0;
            (false, s.sessions.len())
        } else {
            let mut a = a;
            a.id = session_id(&a.refresh_token);
            s.sessions.push(a);
            (true, s.sessions.len())
        }
    })?;
    Ok(r)
}

/// Imports an elevenlabs.io session from the user's `eleven_tts.py`, its
/// `eleven_auth.json` (written when the token rotates; it wins), or a folder
/// holding them. Each import of another account adds a session.
pub fn import_web_session(path: &Path) -> Result<Imported, String> {
    let path = PathBuf::from(crate::workspaces::clean_win_path(path));
    let mut files: Vec<PathBuf> = Vec::new();
    if path.is_dir() {
        for name in ["eleven_tts.py", "eleven_auth.json"] {
            let p = path.join(name);
            if p.is_file() {
                files.push(p);
            }
        }
        if files.is_empty() {
            return Err(format!("No eleven_tts.py or eleven_auth.json in {}", path.display()));
        }
    } else if path.is_file() {
        files.push(path.clone());
        if let Some(dir) = path.parent() {
            let side = dir.join("eleven_auth.json");
            if side.is_file() && side != path {
                files.push(side);
            }
        }
    } else {
        return Err(format!("Not found: {}", path.display()));
    }
    let mut pairs = std::collections::HashMap::new();
    for f in &files {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
        // Later files (the rotated-token sidecar) override earlier ones.
        pairs.extend(scan_pairs(text.trim_start_matches('\u{feff}')));
    }
    let refresh = pairs.get("refresh_token").cloned().unwrap_or_default();
    if refresh.len() < 40 {
        return Err("No ElevenLabs refresh token found in that file.".into());
    }
    let source = files.first().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let auth = WebAuth {
        refresh_token: refresh,
        firebase_api_key: pairs.get("firebase_api_key").cloned().unwrap_or_default(),
        voice_id: pairs.get("voice_id").cloned().unwrap_or_default(),
        model_id: pairs.get("model_id").cloned().unwrap_or_default(),
        source: source.clone(),
        ..Default::default()
    };
    let (voice_id, model_id) = (auth.voice_id.clone(), auth.model_id.clone());
    let (added, sessions) = add_session(auth)?;
    Ok(Imported { voice_id, model_id, source, added, sessions })
}

/// Adds a pasted refresh token as a session.
pub fn set_web_token(refresh_token: &str) -> Result<Imported, String> {
    let token = refresh_token.trim().trim_matches('"');
    if token.len() < 40 || token.contains(char::is_whitespace) {
        return Err("That does not look like an ElevenLabs refresh token.".into());
    }
    let (added, sessions) = add_session(WebAuth { refresh_token: token.to_string(), source: "pasted".into(), ..Default::default() })?;
    Ok(Imported { source: "pasted".into(), added, sessions, ..Default::default() })
}

/// ID tokens in memory by session id, so most calls skip the file.
static ID_TOKENS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (String, u64)>>> = std::sync::LazyLock::new(Default::default);
/// One token exchange at a time.
static REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Turns between sessions, so parallel requests spread over the accounts.
static TURN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn token_url(cfg: &TtsConfig) -> String {
    cfg.extra.get("tokenUrl").and_then(Value::as_str).unwrap_or(TOKEN_URL).to_string()
}

fn api_base(cfg: &TtsConfig) -> String {
    if let Some(b) = cfg.extra.get("apiBase").and_then(Value::as_str) {
        return b.trim_end_matches('/').to_string();
    }
    if is_web(cfg) { WEB_API } else { PUBLIC_API }.to_string()
}

fn is_web(cfg: &TtsConfig) -> bool {
    cfg.auth != "apiKey"
}

/// Why a request failed, which says whether another session may do better.
#[derive(Debug)]
enum Fail {
    /// The character quota of this account is used up.
    Quota(String),
    /// The sign-in was refused.
    Auth(String),
    /// Too many requests at once for this account.
    Busy(String),
    /// The voice is not in this account's library.
    Voice(String),
    /// Anything else (network, bad request): no use trying another account.
    Other(String),
}

impl Fail {
    fn message(self) -> String {
        match self {
            Fail::Quota(m) | Fail::Auth(m) | Fail::Busy(m) | Fail::Voice(m) | Fail::Other(m) => m,
        }
    }
}

fn classify(status: u16, body: &str) -> Fail {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v.pointer("/detail/status").or_else(|| v.pointer("/detail/code")).and_then(Value::as_str).unwrap_or("").to_string();
    let msg = http_error(status, body);
    match (status, code.as_str()) {
        (_, "quota_exceeded") | (402, _) => Fail::Quota(msg),
        (_, "voice_not_found") => Fail::Voice(msg),
        (429, _) | (_, "too_many_concurrent_requests") | (_, "system_busy") => Fail::Busy(msg),
        (401, _) => Fail::Auth(msg),
        _ => Fail::Other(msg),
    }
}

/// A valid ID token for one session, exchanged again when it has less than five minutes left.
async fn bearer(http: &reqwest::Client, cfg: &TtsConfig, sid: &str, force: bool) -> Result<String, Fail> {
    let now = now_secs();
    if !force {
        if let Some((tok, exp)) = ID_TOKENS.lock().unwrap().get(sid).cloned() {
            if exp > now + 300 {
                return Ok(tok);
            }
        }
    }
    let _guard = REFRESH.lock().await;
    let auth = load_store()
        .sessions
        .into_iter()
        .find(|a| a.id == sid)
        .ok_or_else(|| Fail::Auth("That ElevenLabs session was removed.".into()))?;
    // Another call may have exchanged it while this one waited.
    if !force && !auth.id_token.is_empty() && auth.expires_at > now_secs() + 300 {
        ID_TOKENS.lock().unwrap().insert(sid.to_string(), (auth.id_token.clone(), auth.expires_at));
        return Ok(auth.id_token);
    }
    let key = if auth.firebase_api_key.is_empty() { FIREBASE_WEB_KEY } else { auth.firebase_api_key.as_str() };
    let resp = send(|| {
        Ok(http
            .post(token_url(cfg))
            .query(&[("key", key)])
            .header("Origin", SITE)
            .header("Referer", format!("{SITE}/"))
            .header("User-Agent", BROWSER_UA)
            .form(&[("grant_type", "refresh_token"), ("refresh_token", auth.refresh_token.as_str())]))
    })
    .await
    .map_err(Fail::Other)?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let msg = body.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
        return Err(match msg {
            m if m.contains("TOKEN_EXPIRED") || m.contains("INVALID_REFRESH_TOKEN") || m.contains("USER_DISABLED") || m.contains("USER_NOT_FOUND") => Fail::Auth(format!(
                "The ElevenLabs sign-in of {} has expired: sign in on elevenlabs.io again, refresh eleven_tts.py's token, and import it again.",
                info(&auth).label
            )),
            "" => Fail::Other(format!("ElevenLabs sign-in failed (HTTP {})", status.as_u16())),
            m => Fail::Other(format!("ElevenLabs sign-in failed: {m}")),
        });
    }
    let id = body.get("id_token").and_then(Value::as_str).unwrap_or_default().to_string();
    if id.is_empty() {
        return Err(Fail::Other("ElevenLabs sign-in returned no token.".into()));
    }
    let ttl = body
        .get("expires_in")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(3600);
    let expires_at = now_secs() + ttl;
    let rotated = body.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let user_id = body.get("user_id").and_then(Value::as_str).map(str::to_string);
    let email = crate::oauth::jwt_claims(&id).get("email").and_then(Value::as_str).map(str::to_string);
    let (sid2, id2) = (sid.to_string(), id.clone());
    update_store(move |s| {
        if let Some(a) = s.sessions.iter_mut().find(|a| a.id == sid2) {
            a.id_token = id2;
            a.expires_at = expires_at;
            a.expired = false;
            if let Some(rt) = rotated {
                a.refresh_token = rt;
            }
            if let Some(u) = user_id {
                a.user_id = u;
            }
            if let Some(e) = email {
                a.email = e;
            }
        }
    })
    .map_err(Fail::Other)?;
    ID_TOKENS.lock().unwrap().insert(sid.to_string(), (id.clone(), expires_at));
    Ok(id)
}

fn mark_session(sid: &str, f: impl FnOnce(&mut WebAuth) + Send) {
    let _ = update_store(|s| {
        if let Some(a) = s.sessions.iter_mut().find(|a| a.id == sid) {
            f(a);
        }
    });
}

/// The sessions to try, in order: usable ones starting with the next in turn,
/// then those whose quota ran out (soonest reset first), then refused ones.
fn session_order() -> Vec<WebAuth> {
    let now = now_secs();
    let all = load_store().sessions;
    let mut ok: Vec<WebAuth> = all.iter().filter(|a| !a.expired && a.exhausted_until <= now).cloned().collect();
    let mut spent: Vec<WebAuth> = all.iter().filter(|a| !a.expired && a.exhausted_until > now).cloned().collect();
    let refused: Vec<WebAuth> = all.iter().filter(|a| a.expired).cloned().collect();
    if !ok.is_empty() {
        let n = TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % ok.len();
        ok.rotate_left(n);
    }
    spent.sort_by_key(|a| a.exhausted_until);
    ok.into_iter().chain(spent).chain(refused).collect()
}

/// A request with a session's token, as elevenlabs.io itself makes it.
fn as_the_site(req: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    req.bearer_auth(token).header("Origin", SITE).header("Referer", format!("{SITE}/")).header("User-Agent", BROWSER_UA)
}

/// A failed connection in words. Antivirus programs that look into HTTPS put
/// their own certificate in front of the server's, which PUNI does not accept.
fn connect_error(e: &reqwest::Error) -> String {
    let chain = error_chain(e);
    if chain.contains("UnknownIssuer") {
        return "ElevenLabs: something on this PC (an antivirus such as Kaspersky, or a proxy) puts its own certificate in front of the server's, \
                so PUNI refuses the connection. Exclude PUNI.exe from its HTTPS scanning."
            .into();
    }
    format!("ElevenLabs: {chain}")
}

/// Sends the request `make` builds. While the connection itself fails nothing
/// was sent yet: that is tried again, twice.
async fn send<F>(make: F) -> Result<reqwest::Response, String>
where
    F: Fn() -> Result<reqwest::RequestBuilder, String>,
{
    let mut again = 0;
    loop {
        match make()?.send().await {
            Ok(r) => return Ok(r),
            Err(e) if e.is_connect() && again < 2 => {
                again += 1;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(e) => return Err(connect_error(&e)),
        }
    }
}

/// Sends the request `make` builds with the API key, or with one web session
/// after another until one is not refused for its quota, its sign-in, its
/// voice library or too many requests at once.
async fn send_pooled<F>(http: &reqwest::Client, cfg: &TtsConfig, make: F) -> Result<reqwest::Response, String>
where
    F: Fn() -> Result<reqwest::RequestBuilder, String>,
{
    if !is_web(cfg) {
        let key = cfg.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()).ok_or("No ElevenLabs API key: add one in Settings, Voice.")?;
        let resp = send(|| Ok(make()?.header("xi-api-key", key))).await?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        return Err(http_error(status, &body));
    }
    let order = session_order();
    if order.is_empty() {
        return Err("Not signed in to ElevenLabs: import eleven_tts.py in Settings, Voice.".into());
    }
    let mut last: Option<String> = None;
    for a in order {
        let mut force = false;
        loop {
            let tok = match bearer(http, cfg, &a.id, force).await {
                Ok(t) => t,
                Err(Fail::Auth(m)) => {
                    mark_session(&a.id, |x| x.expired = true);
                    last = Some(m);
                    break;
                }
                Err(f) => return Err(f.message()),
            };
            let resp = send(|| Ok(as_the_site(make()?, &tok))).await?;
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                if a.exhausted_until > 0 || a.expired {
                    mark_session(&a.id, |x| {
                        x.exhausted_until = 0;
                        x.expired = false;
                    });
                }
                return Ok(resp);
            }
            let body = resp.text().await.unwrap_or_default();
            match classify(status, &body) {
                Fail::Auth(_) if !force => {
                    // The cached ID token was refused: exchange it again once.
                    ID_TOKENS.lock().unwrap().remove(&a.id);
                    force = true;
                }
                Fail::Auth(m) => {
                    mark_session(&a.id, |x| x.expired = true);
                    last = Some(m);
                    break;
                }
                Fail::Quota(m) => {
                    let until = now_secs() + 6 * 3600;
                    mark_session(&a.id, move |x| x.exhausted_until = until);
                    last = Some(m);
                    break;
                }
                Fail::Busy(m) | Fail::Voice(m) => {
                    last = Some(m);
                    break;
                }
                Fail::Other(m) => return Err(m),
            }
        }
    }
    Err(last.unwrap_or_else(|| "ElevenLabs refused every session.".into()))
}

/// A reqwest error with its causes ("error sending request" alone says little).
fn error_chain(e: &reqwest::Error) -> String {
    let mut s = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

/// Whether an ElevenLabs sign-in or key is there (for speech to text too).
pub fn has_credentials(cfg: &TtsConfig) -> bool {
    if is_web(cfg) {
        web_signed_in()
    } else {
        cfg.api_key.as_deref().is_some_and(|k| !k.trim().is_empty())
    }
}

/// Whether spoken replies can work with this config (switched on, with credentials).
pub fn ready(cfg: &TtsConfig) -> bool {
    cfg.enabled && has_credentials(cfg)
}

/// How many chunks may be synthesized at once: ElevenLabs allows 2 requests at
/// a time per free account for v3/v4 models and 4 for Flash/Turbo (more on paid
/// plans); several web sessions add up. At most 4: playback is one at a time.
pub fn max_parallel(cfg: &TtsConfig) -> usize {
    let m = model_id(cfg).to_ascii_lowercase();
    let per = if m.contains("flash") || m.contains("turbo") { 4 } else { 2 };
    let accounts = if is_web(cfg) {
        let now = now_secs();
        load_store().sessions.iter().filter(|a| !a.expired && a.exhausted_until <= now).count().max(1)
    } else {
        1
    };
    (per * accounts).clamp(1, 4)
}

/// Speech to text with ElevenLabs Scribe (`POST /v1/speech-to-text`); `language`
/// is an ISO code hint, or `None` to detect it.
pub async fn transcribe(http: &reqwest::Client, cfg: &TtsConfig, audio: Vec<u8>, filename: &str, mime: &str, language: Option<&str>) -> Result<String, String> {
    // An account that is refused the default model gets the older one, from then on.
    static DEFAULT_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::Relaxed;
    let chosen = cfg.stt_model.trim();
    if !chosen.is_empty() {
        return transcribe_with(http, cfg, chosen, &audio, filename, mime, language).await;
    }
    if !DEFAULT_REFUSED.load(Relaxed) {
        match transcribe_with(http, cfg, DEFAULT_STT_MODEL, &audio, filename, mime, language).await {
            Err(e) if e.contains("(HTTP 4") && e.to_ascii_lowercase().contains("model") => DEFAULT_REFUSED.store(true, Relaxed),
            r => return r,
        }
    }
    transcribe_with(http, cfg, FALLBACK_STT_MODEL, &audio, filename, mime, language).await
}

async fn transcribe_with(http: &reqwest::Client, cfg: &TtsConfig, model: &str, audio: &[u8], filename: &str, mime: &str, language: Option<&str>) -> Result<String, String> {
    let url = format!("{}/v1/speech-to-text", api_base(cfg));
    let language = language.map(str::trim).filter(|l| !l.is_empty()).map(str::to_string);
    let resp = send_pooled(http, cfg, || {
        let part = reqwest::multipart::Part::bytes(audio.to_vec()).file_name(filename.to_string()).mime_str(mime).map_err(|e| e.to_string())?;
        let mut form = reqwest::multipart::Form::new().text("model_id", model.to_string()).text("tag_audio_events", "false").part("file", part);
        if let Some(l) = &language {
            form = form.text("language_code", l.clone());
        }
        Ok(http.post(&url).multipart(form).timeout(std::time::Duration::from_secs(90)))
    })
    .await?;
    let text = resp.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("ElevenLabs speech to text: {e}"))?;
    Ok(v.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string())
}

/// The voice to use: config.json, else the imported script's, else [`DEFAULT_VOICE`].
pub fn voice_id(cfg: &TtsConfig) -> String {
    if !cfg.voice_id.trim().is_empty() {
        return cfg.voice_id.trim().to_string();
    }
    if is_web(cfg) {
        if let Some(a) = load_store().sessions.into_iter().find(|a| !a.voice_id.is_empty()) {
            return a.voice_id;
        }
    }
    DEFAULT_VOICE.to_string()
}

/// The model to use: config.json, else the imported script's, else a default.
pub fn model_id(cfg: &TtsConfig) -> String {
    if !cfg.model_id.trim().is_empty() {
        return cfg.model_id.trim().to_string();
    }
    if is_web(cfg) {
        if let Some(a) = load_store().sessions.into_iter().find(|a| !a.model_id.is_empty()) {
            return a.model_id;
        }
        return DEFAULT_WEB_MODEL.to_string();
    }
    DEFAULT_API_MODEL.to_string()
}

/// Eleven v3 and later read audio tags such as `[laughs]`; older models say them.
pub fn supports_tags(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("_v3") || m.contains("_v4") || m.contains("_v5")
}

fn http_error(status: u16, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let detail = v
        .pointer("/detail/message")
        .or_else(|| v.get("detail"))
        .or_else(|| v.pointer("/error/message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body.chars().take(300).collect());
    let code = v.pointer("/detail/status").and_then(Value::as_str).unwrap_or("");
    match (status, code) {
        (_, "quota_exceeded") | (402, _) => format!("ElevenLabs: the character quota is used up ({detail})"),
        (401, _) => format!("ElevenLabs refused the sign-in: {detail}"),
        (429, _) => format!("ElevenLabs is busy (too many requests): {detail}"),
        _ => format!("ElevenLabs error (HTTP {status}): {detail}"),
    }
}

/// Synthesizes `text` and hands the audio to `on_data` as it arrives; `on_data`
/// returns `false` to stop early. Returns the number of audio bytes delivered.
pub async fn synthesize<F>(http: &reqwest::Client, cfg: &TtsConfig, text: &str, format: Format, mut on_data: F) -> Result<usize, String>
where
    F: FnMut(&[u8]) -> bool + Send,
{
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    let voice = voice_id(cfg);
    let model = model_id(cfg);
    let base = api_base(cfg);
    let web = is_web(cfg);
    let resp = send_pooled(http, cfg, || {
        let req = if web {
            http.post(format!("{base}/v1/text-to-dialogue/stream"))
                .query(&[("output_format", format.query())])
                .header("x-generation-surface", "Speech Synthesis")
                .json(&json!({
                    "inputs": [{ "text": text, "voice_id": voice }],
                    "model_id": model,
                    "settings": { "stability": cfg.stability, "similarity": cfg.similarity, "text_focus": false },
                    "collect_preference": false,
                }))
        } else {
            http.post(format!("{base}/v1/text-to-speech/{voice}/stream"))
                .query(&[("output_format", format.query())])
                .json(&json!({
                    "text": text,
                    "model_id": model,
                    "voice_settings": { "stability": cfg.stability, "similarity_boost": cfg.similarity },
                }))
        };
        Ok(req.timeout(std::time::Duration::from_secs(120)))
    })
    .await?;
    let mut total = 0usize;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("ElevenLabs: {}", error_chain(&e)))?;
        total += chunk.len();
        if !on_data(&chunk) {
            break;
        }
    }
    Ok(total)
}

/// [`synthesize`] into one buffer.
pub async fn synthesize_bytes(http: &reqwest::Client, cfg: &TtsConfig, text: &str, format: Format) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    synthesize(http, cfg, text, format, |b| {
        out.extend_from_slice(b);
        true
    })
    .await?;
    if out.is_empty() {
        return Err("ElevenLabs returned no audio.".into());
    }
    Ok(out)
}

/// One voice of the account.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Voice {
    pub id: String,
    pub name: String,
    /// "premade", "cloned", "professional", "generated" …
    pub category: String,
    pub description: String,
}

/// The account's voices (`GET /v1/voices`), plus the chosen voice when it comes
/// from the voice library.
pub async fn list_voices(http: &reqwest::Client, cfg: &TtsConfig) -> Result<Vec<Voice>, String> {
    let url = format!("{}/v1/voices", api_base(cfg));
    let resp = send_pooled(http, cfg, || Ok(http.get(&url))).await?;
    let text = resp.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("ElevenLabs voices: {e}"))?;
    let mut out: Vec<Voice> = v.get("voices").and_then(Value::as_array).map(|a| a.iter().filter_map(parse_voice).collect()).unwrap_or_default();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    let want = voice_id(cfg);
    if !out.iter().any(|v| v.id == want) {
        let one = format!("{}/v1/voices/{want}", api_base(cfg));
        if let Ok(resp) = send_pooled(http, cfg, || Ok(http.get(&one))).await {
            if let Some(v) = resp.json::<Value>().await.ok().as_ref().and_then(parse_voice) {
                out.insert(0, v);
            }
        }
    }
    Ok(out)
}

fn parse_voice(x: &Value) -> Option<Voice> {
    let id = x.get("voice_id")?.as_str()?.to_string();
    let labels = x.get("labels");
    let description = ["gender", "accent", "language", "descriptive", "use_case"]
        .iter()
        .filter_map(|k| labels.and_then(|l| l.get(*k)).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    Some(Voice {
        id,
        name: x.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
        category: x.get("category").and_then(Value::as_str).unwrap_or("").to_string(),
        description,
    })
}

/// Characters used and allowed this month.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub tier: String,
    pub used: u64,
    pub limit: u64,
    /// Unix seconds of the next reset (0 when unknown).
    pub reset_at: i64,
}

fn parse_usage(text: &str) -> Result<Usage, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("ElevenLabs usage: {e}"))?;
    Ok(Usage {
        tier: v.get("tier").and_then(Value::as_str).unwrap_or("").to_string(),
        used: v.get("character_count").and_then(Value::as_u64).unwrap_or(0),
        limit: v.get("character_limit").and_then(Value::as_u64).unwrap_or(0),
        reset_at: v.get("next_character_count_reset_unix").and_then(Value::as_i64).unwrap_or(0),
    })
}

/// The quota of the API key, or of the first usable web session.
pub async fn usage(http: &reqwest::Client, cfg: &TtsConfig) -> Result<Usage, String> {
    let url = format!("{}/v1/user/subscription", api_base(cfg));
    let resp = send_pooled(http, cfg, || Ok(http.get(&url))).await?;
    parse_usage(&resp.text().await.unwrap_or_default())
}

/// The quota of every web session (the API key's when `auth` is "apiKey"). A
/// session found out of characters waits until its reset; one with characters
/// left is used again.
pub async fn usage_all(http: &reqwest::Client, cfg: &TtsConfig) -> Vec<(SessionInfo, Result<Usage, String>)> {
    if !is_web(cfg) {
        return vec![(SessionInfo { label: "API key".into(), ..Default::default() }, usage(http, cfg).await)];
    }
    let url = format!("{}/v1/user/subscription", api_base(cfg));
    let mut out = Vec::new();
    for a in load_store().sessions {
        let r = async {
            let tok = bearer(http, cfg, &a.id, false).await.map_err(Fail::message)?;
            let resp = send(|| Ok(as_the_site(http.get(&url), &tok))).await?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                return Err(http_error(status, &text));
            }
            parse_usage(&text)
        }
        .await;
        if let Ok(u) = &r {
            let until = if u.limit > 0 && u.used >= u.limit { (u.reset_at.max(0) as u64).max(now_secs() + 3600) } else { 0 };
            if until != a.exhausted_until || a.expired {
                mark_session(&a.id, move |x| {
                    x.exhausted_until = until;
                    x.expired = false;
                });
            }
        }
        let fresh = load_store().sessions.into_iter().find(|x| x.id == a.id).unwrap_or(a);
        out.push((info(&fresh), r));
    }
    out
}

// ---------------------------------------------------------------------------
// Cached lines (the mascot's phrases)
// ---------------------------------------------------------------------------

fn fnv64(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.as_bytes().iter().chain(std::iter::once(&0u8)) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Where the PCM audio of a fixed line is cached for this voice and model.
pub fn cache_file(cfg: &TtsConfig, text: &str) -> PathBuf {
    let key = fnv64(&[&voice_id(cfg), &model_id(cfg), &format!("{:.2}/{:.2}", cfg.stability, cfg.similarity), text.trim()]);
    data_dir().join("cache").join("tts").join(format!("{key:016x}.pcm"))
}

/// The PCM audio of a fixed line, from the cache or synthesized once and kept.
pub async fn cached_pcm(http: &reqwest::Client, cfg: &TtsConfig, text: &str) -> Result<Vec<u8>, String> {
    let path = cache_file(cfg, text);
    if let Ok(b) = std::fs::read(&path) {
        if b.len() > 1000 {
            return Ok(b);
        }
    }
    let bytes = synthesize_bytes(http, cfg, &speakable(text, supports_tags(&model_id(cfg))), Format::Pcm).await?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, &bytes);
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Turning a markdown answer into speech
// ---------------------------------------------------------------------------

/// The part of the system prompt that tells the model it has a voice. Without
/// it, asked to tell a story it makes an audio file and sends that.
pub fn voice_prompt() -> &'static str {
    "# Your voice\n\n\
     You can speak. Replies to spoken messages are always heard, word for word as you write them. A reply to a typed \
     message is heard, too, when you begin it with `[speak]` (next to the mood tag, if there is one). Do that whenever the \
     user wants to hear you: a story, a joke, a laugh, a song, a poem, something read out, \"say it\".\n\
     Then perform it right there in the reply: what you write is what they hear. Never make an audio file for that, and \
     never say that you recorded or sent something.\n\
     `text_to_speech` only saves an MP3 file. Use it when the user asks for a file or recording to keep or pass on."
}

/// Whether answers can be heard with this config: the voice is set up and not switched off.
pub fn can_speak(cfg: &TtsConfig) -> bool {
    ready(cfg) && cfg.speak_replies != "off"
}

/// Somebody who speaks with PUNI wants a file only when they say so.
pub fn wants_file(text: &str) -> bool {
    let t = text.to_lowercase();
    ["mp3", "wav", "file", "tệp", "tập tin", "audio", "tải về", "tải xuống", "lưu", "ghi âm", "thu âm", "bản thu", "download", "save", "record"].iter().any(|w| t.contains(w))
}

/// The note added to a spoken message, so the model answers for the ear.
pub fn voice_note(cfg: &TtsConfig) -> String {
    let mut note = String::from(
        "[Voice: the user said this aloud (speech-to-text, so expect small mistakes and similar-sounding words). \
         You are talking with them: every word you write is your voice, heard as you write it. Talk in the user's \
         language, naturally, two to five sentences for a question, with no tables, code blocks, links or emoji. \
         When they want to hear something (a story, a joke, a laugh, a song, a poem), perform it right here and in \
         full, as long as it needs: never make an audio file for it, never say that you recorded or sent something.",
    );
    note.push_str(
        " If you used tools or made something (code, files, images, a plan), begin the final answer \
         with one or two short sentences saying what you did and how it turned out: only that part \
         is read aloud; details, code and lists follow on screen.",
    );
    note.push_str(
        " The user is waiting in silence: answer at once from what you know. The date and time stand in <sent> in \
         front of the message; use a tool only when the answer is impossible without it.",
    );
    note.push_str(
        " If the message was plainly cut off in the middle (an unfinished sentence, or only a filler such \
         as \"\u{1edd}\u{2026}\"), answer with exactly [wait] and nothing else: the microphone stays open and the rest follows. \
         When you can tell what they want, answer it.",
    );
    note.push_str(
        " When they say goodbye or end the talk in any words (bye, good night, see you, that's all, thanks that's it), \
         answer with a short, warm goodbye in their language and put [bye] at the very end: the conversation closes once it is said. \
         Never use [bye] while they still want something.",
    );
    if cfg.audio_tags && supports_tags(&model_id(cfg)) {
        note.push_str(
            " Voice tags in square brackets act with your voice where they fit: [laughs], [giggles], [whispers], \
             [sighs], [excited], [curious], [sings]. At most two in an ordinary answer; as many as it needs when you perform.",
        );
    }
    note.push(']');
    note
}

fn is_emoji(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE0F | 0x200D)
}

/// Cleans markdown inline markup for speech.
fn clean_inline(text: &str, keep_tags: bool) -> String {
    static LINK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static URL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static TAG: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static HTML: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let link = LINK.get_or_init(|| regex::Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").unwrap());
    let url = URL.get_or_init(|| regex::Regex::new(r"(?:https?://|www\.)\S+").unwrap());
    let tag = TAG.get_or_init(|| regex::Regex::new(r"\[[^\]\[]{1,48}\]").unwrap());
    let html = HTML.get_or_init(|| regex::Regex::new(r"</?[a-zA-Z][^>]{0,40}>").unwrap());
    let mut s = link.replace_all(text, "$1").to_string();
    s = url.replace_all(&s, "").to_string();
    s = html.replace_all(&s, " ").to_string();
    if !keep_tags {
        s = tag.replace_all(&s, "").to_string();
    }
    let s: String = s.chars().filter(|c| !matches!(c, '*' | '`' | '#' | '|') && !is_emoji(*c)).collect();
    // `_emphasis_` but not snake_case.
    let s = s.split(' ').map(|w| w.trim_matches('_')).collect::<Vec<_>>().join(" ");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_line_markers(line: &str) -> &str {
    let t = line.trim_start();
    let t = t.trim_start_matches('>').trim_start();
    let t = t.trim_start_matches('#').trim_start();
    for m in ["- [ ] ", "- [x] ", "- ", "* ", "+ ", "\u{2022} "] {
        if let Some(r) = t.strip_prefix(m) {
            return r;
        }
    }
    // "1. " / "1) "
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits < 4 {
        let rest = &t[digits..];
        if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return r;
        }
    }
    t
}

fn is_stop(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '\u{2026}' | '\u{3002}' | '\u{FF01}' | '\u{FF1F}')
}

fn ends_sentence(s: &str) -> bool {
    s.trim_end().chars().last().is_some_and(|c| is_stop(c) || matches!(c, ':' | ';'))
}

/// Words that make a tag for the voice: how something is said, and the sounds
/// ElevenLabs knows (its guide for v3/v4, and what [`voice_note`] asks for).
const VOICE_WORDS: &[&str] = &[
    // sounds of a person
    "laugh", "laughs", "laughing", "laughter", "giggle", "giggles", "giggling", "chuckle", "chuckles", "chuckling", "sigh", "sighs", "sighing", "whisper", "whispers", "whispering", "whispered",
    "exhale", "exhales", "exhaling", "inhale", "inhales", "inhaling", "breathes", "breathing", "gasp", "gasps", "gasping", "cry", "cries", "crying", "sob", "sobs", "sobbing", "snorts", "snorting",
    "wheezes", "wheezing", "gulps", "gulping", "swallows", "swallowing", "coughs", "coughing", "sniffs", "sniffles", "yawns", "yawning", "groans", "groaning", "throat", "cracking",
    // ways to say something
    "sing", "sings", "singing", "hum", "hums", "humming", "shout", "shouts", "shouting", "yells", "yelling", "mutters", "muttering", "mumbles", "mumbling", "stutters", "stuttering", "stammers",
    "pause", "pauses", "hesitates", "hesitating", "interrupting", "overlapping", "jumping", "softly", "gently", "quietly", "loudly", "slowly", "quickly", "rushed", "deadpan", "robotic", "dramatic", "dramatically",
    // feelings
    "excited", "excitedly", "curious", "curiously", "happy", "happily", "sad", "sadly", "angry", "angrily", "annoyed", "appalled", "thoughtful", "thoughtfully", "surprised", "sarcastic", "sarcastically",
    "mischievous", "mischievously", "playful", "playfully", "cheerful", "cheerfully", "delighted", "amazed", "impressed", "awe", "warm", "warmly", "tender", "tenderly", "loving", "lovingly", "reassuring",
    "sympathetic", "questioning", "professional", "dismissive", "cute", "nervous", "nervously", "alarmed", "panicking", "sheepish", "sheepishly", "shyly", "frustrated", "desperately", "cautiously", "calm", "calmly",
    "tired", "sleepy", "reflective", "wistful", "hopeful", "relieved", "proudly", "teasing", "teasingly", "sincere",
    // sounds around them
    "applause", "clapping", "gunshot", "explosion", "beeping", "woo", "fart",
];

/// Words that go with those, and make no tag alone.
const WITH_VOICE_WORDS: &[&str] = &[
    "a", "an", "and", "the", "in", "into", "of", "with", "to", "then", "up", "but", "very", "slightly", "more", "less", "still", "almost", "hard", "harder", "deep", "deeply", "sharply", "hysterically",
    "uncontrollably", "stifling", "genuine", "belly", "short", "long", "brief", "low", "high", "steady", "binary", "normally", "starts", "starting", "stops", "stopping", "abruptly", "clears", "clearing",
    "speaks", "speaking", "voice", "tone", "conversational", "intimate", "narration", "measured", "pace", "faint", "amusement", "wonder", "gentle", "soft", "quiet",
];

/// Whether the words of `[…]` tell the voice something: `laughs harder`, `warm,
/// conversational tone`, `strong French accent`. Not `name`, `a, b`, `options`.
fn is_voice_tag(words: &str) -> bool {
    let low = words.to_ascii_lowercase();
    let words: Vec<&str> = low.split([' ', ',', '-']).filter(|w| !w.is_empty()).collect();
    if let [_, .., "accent"] = words[..] {
        return words.len() <= 4;
    }
    let of_voice = |w: &&str| VOICE_WORDS.contains(w);
    words.iter().any(of_voice) && words.iter().all(|w| of_voice(w) || WITH_VOICE_WORDS.contains(w))
}

/// Audio tags (`[laughs]`, `[whispers]` …) removed for display, outside code.
/// Other words in square brackets are the answer's own (`Dear [name]`, `[a, b]`).
pub fn strip_audio_tags(text: &str) -> std::borrow::Cow<'_, str> {
    static TAG: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tag = TAG.get_or_init(|| regex::Regex::new(r"\[[a-z][A-Za-z ,'\-]{1,48}\]").unwrap());
    if !text.contains('[') || !tag.is_match(text) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence || !line.contains('[') {
            out.push_str(line);
            continue;
        }
        // Inline code spans stay as they are.
        for (j, part) in line.split('`').enumerate() {
            if j > 0 {
                out.push('`');
            }
            if j % 2 == 1 {
                out.push_str(part);
                continue;
            }
            let mut last = 0;
            for m in tag.find_iter(part) {
                let next = part[m.end()..].chars().next();
                if matches!(next, Some('(') | Some('[') | Some(':')) || !is_voice_tag(&part[m.start() + 1..m.end() - 1]) {
                    continue;
                }
                out.push_str(&part[last..m.start()]);
                last = m.end();
                // Do not leave two spaces (or a space at the line start) behind.
                if (out.ends_with(' ') || out.is_empty() || out.ends_with('\n')) && part[last..].starts_with(' ') {
                    last += 1;
                }
            }
            out.push_str(&part[last..]);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// The part of an answer worth saying when work was done: its opening
/// sentences, up to the first code block or table, at most `max_chars`.
pub fn spoken_summary(markdown: &str, max_chars: usize, keep_tags: bool) -> String {
    let mut sp = Splitter::new(max_chars, keep_tags).stop_at_blocks();
    let mut parts = sp.push(markdown);
    parts.extend(sp.finish());
    parts.join(" ")
}

/// A whole answer as text to read aloud: code blocks, tables, links, markup
/// and emoji removed; `keep_tags` keeps `[laughs]`-style audio tags.
pub fn speakable(markdown: &str, keep_tags: bool) -> String {
    let mut sp = Splitter::new(usize::MAX, keep_tags);
    let mut parts = sp.push(markdown);
    parts.extend(sp.finish());
    parts.join(" ")
}

/// Turns a streamed markdown answer into spoken chunks: the first as soon as a
/// sentence is complete, later ones of a few sentences each, at most
/// `max_chars` in all.
pub struct Splitter {
    raw: String,
    /// Cleaned text of complete lines (and complete sentences of the current line) not yet emitted.
    ready: String,
    in_code: bool,
    /// Part of the current raw line was already consumed (its markers are gone).
    mid_line: bool,
    emitted: usize,
    spent: usize,
    max_chars: usize,
    keep_tags: bool,
    done: bool,
    /// Stop at the first code block or table (they are shown, not said).
    stop_at_blocks: bool,
    /// A block was reached: say what came before it, then nothing more.
    cut: bool,
}

/// Later chunks are at least this long (the first goes out after one sentence).
const CHUNK_MIN: usize = 160;
const CHUNK_MAX: usize = 420;

impl Splitter {
    pub fn new(max_chars: usize, keep_tags: bool) -> Self {
        Self {
            raw: String::new(),
            ready: String::new(),
            in_code: false,
            mid_line: false,
            emitted: 0,
            spent: 0,
            max_chars,
            keep_tags,
            done: false,
            stop_at_blocks: false,
            cut: false,
        }
    }

    /// Stops at the first code block or table: the words before it are the answer to say.
    pub fn stop_at_blocks(mut self) -> Self {
        self.stop_at_blocks = true;
        self
    }

    /// Characters handed out so far.
    pub fn spent(&self) -> usize {
        self.spent
    }

    fn add_ready(&mut self, cleaned: &str, line_end: bool) {
        let c = cleaned.trim();
        if c.is_empty() {
            return;
        }
        if !self.ready.is_empty() && !self.ready.ends_with(' ') {
            self.ready.push(' ');
        }
        self.ready.push_str(c);
        // A line without closing punctuation (a heading, a list item) still gets a pause.
        if line_end && !ends_sentence(c) {
            self.ready.push('.');
        }
    }

    fn feed_line(&mut self, line: &str) {
        let t = line.trim();
        if self.stop_at_blocks && !self.in_code && (t.starts_with("```") || t.starts_with("~~~") || t.starts_with('|')) {
            self.cut = true;
            return;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            self.in_code = !self.in_code;
            self.mid_line = false;
            return;
        }
        if self.in_code {
            return;
        }
        let is_table = t.starts_with('|') || (t.chars().all(|c| matches!(c, '-' | ':' | '|' | ' ')) && t.contains('-') && t.contains('|'));
        let is_rule = t.len() >= 3 && t.chars().all(|c| matches!(c, '-' | '*' | '_' | ' '));
        if !(is_table || is_rule) {
            let body = if self.mid_line { line } else { strip_line_markers(line) };
            let cleaned = clean_inline(body, self.keep_tags);
            self.add_ready(&cleaned, true);
        }
        self.mid_line = false;
    }

    /// Moves complete sentences of the unfinished last line into `ready`.
    fn take_partial(&mut self) {
        if self.in_code {
            return;
        }
        let t = self.raw.trim_start();
        if t.is_empty() || t.starts_with('`') || t.starts_with('~') || t.starts_with('|') {
            return;
        }
        // The last sentence end followed by a space.
        let mut cut = None;
        let mut prev: Option<(usize, char)> = None;
        for (i, c) in self.raw.char_indices() {
            if c == ' ' {
                if let Some((pi, pc)) = prev {
                    if is_stop(pc) {
                        cut = Some(pi + pc.len_utf8());
                    }
                }
            }
            prev = Some((i, c));
        }
        let Some(cut) = cut else { return };
        let part: String = self.raw[..cut].to_string();
        // An unclosed link or inline code would be cut in half: wait for more.
        if part.matches('[').count() != part.matches(']').count() || part.matches('(').count() < part.matches("](").count() || part.matches('`').count() % 2 == 1 {
            return;
        }
        let body = if self.mid_line { part.as_str() } else { strip_line_markers(&part) };
        let cleaned = clean_inline(body, self.keep_tags);
        self.add_ready(&cleaned, false);
        self.raw.drain(..cut);
        self.mid_line = true;
    }

    fn emit(&mut self, force: bool) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            if self.done {
                self.ready.clear();
                break;
            }
            let len = self.ready.chars().count();
            if len == 0 {
                break;
            }
            let want = if self.emitted == 0 { 1 } else { CHUNK_MIN };
            if len < want && !force {
                break;
            }
            // Cut at the last sentence end within CHUNK_MAX characters.
            let mut take = self.ready.len();
            if len > CHUNK_MAX {
                let limit = self.ready.char_indices().nth(CHUNK_MAX).map(|(i, _)| i).unwrap_or(self.ready.len());
                let head = &self.ready[..limit];
                take = head
                    .char_indices()
                    .filter(|(i, c)| (is_stop(*c) || *c == ';') && head[i + c.len_utf8()..].starts_with(' '))
                    .map(|(i, c)| i + c.len_utf8())
                    .last()
                    .or_else(|| head.rfind(' '))
                    .unwrap_or(limit);
            }
            let mut chunk: String = self.ready[..take].trim().to_string();
            self.ready = self.ready[take..].trim_start().to_string();
            // The budget for the whole answer.
            let room = self.max_chars.saturating_sub(self.spent);
            if chunk.chars().count() > room {
                let limit = chunk.char_indices().nth(room).map(|(i, _)| i).unwrap_or(chunk.len());
                let head = &chunk[..limit];
                let end = head.char_indices().filter(|(_, c)| is_stop(*c)).map(|(i, c)| i + c.len_utf8()).last().unwrap_or(0);
                chunk = head[..end].trim().to_string();
                self.done = true;
            }
            if !chunk.is_empty() {
                self.spent += chunk.chars().count();
                self.emitted += 1;
                out.push(chunk);
            }
            if self.spent >= self.max_chars {
                self.done = true;
            }
        }
        out
    }

    /// Adds streamed text; returns the chunks ready to speak.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        if self.done {
            return Vec::new();
        }
        self.raw.push_str(delta);
        while let Some(nl) = self.raw.find('\n') {
            let line: String = self.raw[..nl].trim_end_matches('\r').to_string();
            self.raw.drain(..=nl);
            self.feed_line(&line);
            if self.cut {
                return self.end_at_cut();
            }
        }
        self.take_partial();
        self.emit(false)
    }

    fn end_at_cut(&mut self) -> Vec<String> {
        self.raw.clear();
        let out = self.emit(true);
        self.done = true;
        out
    }

    /// Whether a code block or table ended what is said.
    pub fn was_cut(&self) -> bool {
        self.cut
    }

    /// Nothing more will come: a block was reached, or the answer is as long as
    /// it may be.
    pub fn is_full(&self) -> bool {
        self.done
    }

    /// The end of the answer: returns what is left.
    pub fn finish(&mut self) -> Vec<String> {
        if !self.raw.is_empty() && !self.done {
            let rest = std::mem::take(&mut self.raw);
            self.feed_line(&rest);
            if self.cut {
                return self.end_at_cut();
            }
        }
        self.emit(true)
    }
}

// ---------------------------------------------------------------------------
// The `text_to_speech` tool
// ---------------------------------------------------------------------------

pub fn tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "text_to_speech",
            "description": "Save spoken text as an MP3 file, with the user's ElevenLabs voice. Only for a user who asks for an audio file or a recording to keep or pass on. Not for being heard: what you write in a spoken conversation is heard anyway, and a reply beginning with [speak] is read aloud. Eleven v3/v4 voices understand audio tags in square brackets such as [laughs], [whispers], [sighs], [excited]. Returns the file path.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "What to say (up to 5000 characters)." },
                    "voice_id": { "type": "string", "description": "An ElevenLabs voice id; omit for the user's chosen voice." },
                    "path": { "type": "string", "description": "Where to save the MP3, relative to the working folder; omit to save it in PUNI's media folder." }
                },
                "required": ["text"]
            }
        }
    })
}

pub async fn tool(http: &reqwest::Client, cfg: &Config, scope: &WorkspaceScope, args: &Value) -> Result<String, String> {
    let text = args.get("text").and_then(Value::as_str).unwrap_or("").trim();
    if text.is_empty() {
        return Err("missing 'text'".into());
    }
    if text.chars().count() > TOOL_MAX_CHARS {
        return Err(format!("The text is longer than {TOOL_MAX_CHARS} characters: split it into several files."));
    }
    let mut tts = cfg.tts.clone();
    if let Some(v) = args.get("voice_id").and_then(Value::as_str).filter(|v| !v.trim().is_empty()) {
        tts.voice_id = v.trim().to_string();
    }
    let dest = match args.get("path").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => {
            let mut path = crate::workspaces::resolve_scoped_path(p, scope).map_err(|(_, e)| e)?;
            if path.extension().is_none() {
                path.set_extension("mp3");
            }
            path
        }
        None => media_dir().join("tts").join(format!("tts_{}.mp3", chrono::Local::now().format("%Y%m%d_%H%M%S"))),
    };
    let audio = synthesize_bytes(http, &tts, text, Format::Mp3).await?;
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&dest, &audio).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(format!(
        "Saved {} characters of speech to {} ({} KB, voice {}, model {}).",
        text.chars().count(),
        dest.display(),
        audio.len() / 1024,
        voice_id(&tts),
        model_id(&tts)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speak_all(chunks: &[&str], max: usize) -> Vec<String> {
        let mut s = Splitter::new(max, true);
        let mut out = Vec::new();
        for c in chunks {
            out.extend(s.push(c));
        }
        out.extend(s.finish());
        out
    }

    #[test]
    fn scans_script_and_sidecar_pairs() {
        let py = r#"CONFIG = {
    "firebase_api_key": "AIzaKEY",
    "refresh_token": "AMf-abc",
    "voice_id": "voice1",  # comment
    "model_id": "eleven_v4_exp",
}"#;
        let p = scan_pairs(py);
        assert_eq!(p["firebase_api_key"], "AIzaKEY");
        assert_eq!(p["refresh_token"], "AMf-abc");
        assert_eq!(p["voice_id"], "voice1");
        assert_eq!(p["model_id"], "eleven_v4_exp");
        let side = r#"{"refreshToken": "AMf-new"}"#;
        assert_eq!(scan_pairs(side)["refresh_token"], "AMf-new");
    }

    #[test]
    fn cleans_markdown_for_speech() {
        let md = "# Title\n\nHere is **bold** and `code` and a [link](https://x.y/z).\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n- first item\n- second item\n\nSee https://example.com now \u{1F389}.";
        let s = speakable(md, false);
        assert_eq!(s, "Title. Here is bold and code and a link. first item. second item. See now .");
    }

    #[test]
    fn keeps_audio_tags_only_when_asked() {
        assert_eq!(speakable("[laughs] That is funny.", true), "[laughs] That is funny.");
        assert_eq!(speakable("[laughs] That is funny.", false), "That is funny.");
        // Links are never tags.
        assert_eq!(speakable("Open [the docs](http://a.b).", true), "Open the docs.");
    }

    #[test]
    fn first_sentence_comes_out_early() {
        let mut s = Splitter::new(1000, false);
        assert!(s.push("Xin chào").is_empty());
        assert_eq!(s.push(" bạn! Hôm nay"), vec!["Xin chào bạn!".to_string()]);
        // Later chunks wait for more text.
        assert!(s.push(" trời đẹp. ").is_empty());
        assert_eq!(s.finish(), vec!["Hôm nay trời đẹp.".to_string()]);
    }

    #[test]
    fn code_blocks_split_across_deltas_are_skipped() {
        let out = speak_all(&["Run this:\n``", "`sh\ncargo build", "\n```\nDone. ", "That is all."], 1000);
        assert_eq!(out.join(" | "), "Run this: | Done. That is all.");
    }

    #[test]
    fn long_answers_are_chunked_and_capped() {
        let sentence = "Đây là một câu khá dài để kiểm tra việc chia đoạn khi đọc. ";
        let text = sentence.repeat(30);
        let out = speak_all(&[&text], 100_000);
        assert!(out.len() >= 4, "{out:?}");
        assert!(out.iter().all(|c| c.chars().count() <= CHUNK_MAX), "{out:?}");
        assert!(out.iter().all(|c| c.ends_with('.')), "{out:?}");
        // The budget stops at a sentence end.
        let capped = speak_all(&[&text], 150);
        let total: usize = capped.iter().map(|c| c.chars().count()).sum();
        assert!(total <= 150 && total > 50, "{capped:?}");
        assert!(capped.last().unwrap().ends_with('.'));
    }

    #[test]
    fn unclosed_links_wait_for_the_rest() {
        let mut s = Splitter::new(1000, true);
        assert!(s.push("See [the guide. ").is_empty());
        let mut out = s.push("now](http://a.b/c). Bye. ");
        out.extend(s.finish());
        assert_eq!(out.join(" "), "See the guide. now. Bye.");
    }

    #[test]
    fn note_mentions_tags_only_for_new_models() {
        let mut cfg = TtsConfig { model_id: "eleven_v4".into(), auth: "apiKey".into(), ..Default::default() };
        assert!(voice_note(&cfg).contains("[laughs]"));
        cfg.model_id = "eleven_flash_v2_5".into();
        assert!(!voice_note(&cfg).contains("[laughs]"));
        cfg.model_id = "eleven_v4".into();
        cfg.audio_tags = false;
        assert!(!voice_note(&cfg).contains("[laughs]"));
    }

    #[test]
    fn audio_tags_are_hidden_on_screen_only_outside_code() {
        assert_eq!(strip_audio_tags("Chào bạn! [laughs] Mình là PUNI."), "Chào bạn! Mình là PUNI.");
        assert_eq!(strip_audio_tags("[whispers] Bí mật nhé. [sighs]"), "Bí mật nhé. ");
        assert_eq!(strip_audio_tags("[warm, conversational tone] Hi"), "Hi");
        // The answer the user saw with its tag showing.
        assert_eq!(
            strip_audio_tags("Mình đang ngồi chờ bạn giao việc thôi, chưa làm gì cả. [laughs] Bạn muốn mình giúp gì tiếp nào?"),
            "Mình đang ngồi chờ bạn giao việc thôi, chưa làm gì cả. Bạn muốn mình giúp gì tiếp nào?"
        );
        // Not tags: links, task boxes, footnotes, capitals, code.
        let keep = "See [the docs](http://a.b), [ref][1], - [x] done, [1], [Note] and `[a-z]+`.\n```\nlet v = [a, b];\n#[derive(debug)]\n```";
        assert_eq!(strip_audio_tags(keep), keep);
        assert!(matches!(strip_audio_tags("no tags here"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn ordinary_words_in_brackets_stay() {
        for keep in [
            "Hàm số f liên tục trên đoạn [a, b] và khả vi trên (a, b).",
            "Dear [name],\nThank you for your order [order number]. Please pay by [date].",
            "robocopy nguồn đích [options]",
            "Lấy nums[mid] rồi so với [mid]",
            "git commit [file] [a voice] [the tone] [very long] [accent] [speak]",
        ] {
            assert_eq!(strip_audio_tags(keep), keep);
        }
        // What the voice note asks for, and tags from ElevenLabs' own guide.
        for tag in [
            "laughs", "giggles", "whispers", "sighs", "excited", "curious", "sings", "laughs harder", "starts laughing", "exhales sharply", "clears throat", "short pause", "sarcastic", "mischievously", "strong French accent",
            "frustrated sigh", "with genuine belly laugh", "singing quickly", "robotic voice, deadpan", "pause, then normally", "jumping in", "warm, conversational tone, faint amusement",
        ] {
            assert_eq!(strip_audio_tags(&format!("Này! [{tag}] Nghe nhé.")), "Này! Nghe nhé.", "{tag}");
        }
    }

    #[test]
    fn summaries_stop_at_code() {
        let md = "Mình đã tạo file `hello.py` và chạy thử, nó in ra lời chào. Bạn xem bên dưới nhé.\n\n```python\nprint('hi')\n```\n\nGiải thích thêm: hàm này rất đơn giản.";
        assert_eq!(spoken_summary(md, 300, false), "Mình đã tạo file hello.py và chạy thử, nó in ra lời chào. Bạn xem bên dưới nhé.");
        let mut sp = Splitter::new(1000, false).stop_at_blocks();
        let mut out = sp.push("Xong rồi! Đây là bảng:\n| a | b |\n");
        assert!(sp.was_cut());
        out.extend(sp.push("Còn nữa. "));
        out.extend(sp.finish());
        assert_eq!(out.join(" | "), "Xong rồi! Đây là bảng:");
        // Long summaries stop at a sentence end within the budget.
        let long = "Câu thứ nhất khá dài để thử. Câu thứ hai cũng dài để thử nghiệm. Câu thứ ba vượt quá giới hạn rồi.";
        assert_eq!(spoken_summary(long, 70, false), "Câu thứ nhất khá dài để thử. Câu thứ hai cũng dài để thử nghiệm.");
    }

    #[test]
    fn quota_errors_read_well() {
        let e = http_error(401, r#"{"detail":{"status":"quota_exceeded","message":"This request exceeds your quota."}}"#);
        assert!(e.contains("quota is used up"), "{e}");
        let e = http_error(500, "oops");
        assert!(e.contains("HTTP 500") && e.contains("oops"));
    }
}
