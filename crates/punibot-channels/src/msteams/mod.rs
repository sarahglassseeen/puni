//! Microsoft Teams through the Bot Framework (port of nanobot's
//! `channels/msteams/runtime.py`).
//!
//! A small HTTP listener (`host`:`port`, `path`, default
//! `0.0.0.0:3978/api/messages`) receives activities; the user exposes it
//! through a public HTTPS URL set as the bot's messaging endpoint. Inbound
//! requests carry a Bot Framework JWT that is checked against the OpenID
//! metadata keys (RS256, issuer, audience = `appId`, expiry, `serviceurl`).
//! Replies go to `serviceUrl/v3/conversations/{id}/activities[/{replyToId}]`
//! with a client-credentials token from Microsoft Entra ID.
//!
//! As in nanobot: personal (1:1) chats only, text in and out, `<at>`
//! mentions stripped, Teams reply-quote wrappers turned into "User is
//! replying to: …". Conversation references are kept in
//! `<data>/msteams/conversations.json` (pruned by `refTtlDays`, web chat and
//! non-personal ones dropped) so proactive messages reach the chat.
//!
//! Hidden settings for tests: `openIdConfigUrl`, `tokenUrl`,
//! `allowInsecureServiceUrl` (accept `http://` service URLs).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use punibot_core::channels::{async_trait, text, Channel, ChannelContext, ChannelFactory, Inbound, Outbound, SendError, Stop, Target};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{util, webhook};

const OPENID_URL: &str = "https://login.botframework.com/v1/.well-known/openidconfiguration";
const ISSUER: &str = "https://api.botframework.com";
const SCOPE: &str = "https://api.botframework.com/.default";
const WEBCHAT_HOST: &str = "webchat.botframework.com";
const DEFAULT_TRUSTED: &[&str] = &[
    "smba.trafficmanager.net",
    "smba.infra.gcc.teams.microsoft.com",
    "smba.infra.gov.teams.microsoft.us",
    "smba.infra.dod.teams.microsoft.us",
    "*.botframework.com",
];
const KEY_CACHE: Duration = Duration::from_secs(3600);
const CLOCK_SKEW: i64 = 300;
const MAX_BODY: usize = 1024 * 1024;
const MAX_TEXT: usize = 20_000;

pub struct Factory;

#[derive(Clone)]
struct Cfg {
    app_id: String,
    app_password: String,
    host: String,
    port: u16,
    path: String,
    reply_in_thread: bool,
    mention_only_response: String,
    validate_auth: bool,
    ref_ttl_days: i64,
    prune_webchat: bool,
    prune_non_personal: bool,
    touch_interval: i64,
    trusted_hosts: Vec<String>,
    allow_http: bool,
    openid_url: String,
    token_url: String,
}

impl Cfg {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let app_id = ctx.str("appId");
        let app_password = ctx.str_raw("appPassword").trim().to_string();
        if app_id.is_empty() || app_password.is_empty() {
            return Err("Microsoft Teams needs appId and appPassword (from the Azure bot registration).".into());
        }
        let port = u16::try_from(ctx.int("port", 3978)).ok().filter(|p| *p > 0).ok_or("port must be 1-65535")?;
        let path = ctx.str_or("path", "/api/messages");
        if !path.starts_with('/') {
            return Err("path must start with \"/\".".into());
        }
        let tenant = ctx.str_or("tenantId", "botframework.com");
        let mut trusted = ctx.list("trustedServiceUrlHosts");
        if trusted.is_empty() {
            trusted = DEFAULT_TRUSTED.iter().map(|s| s.to_string()).collect();
        }
        Ok(Self {
            app_id,
            app_password,
            host: ctx.str_or("host", "0.0.0.0"),
            port,
            path,
            reply_in_thread: ctx.bool("replyInThread", true),
            mention_only_response: ctx.str_or_raw("mentionOnlyResponse", "Hi — what can I help with?"),
            validate_auth: ctx.bool("validateInboundAuth", true),
            ref_ttl_days: ctx.int("refTtlDays", 30).max(1),
            prune_webchat: ctx.bool("pruneWebChatRefs", true),
            prune_non_personal: ctx.bool("pruneNonPersonalRefs", true),
            touch_interval: ctx.int("refTouchIntervalS", 300).max(0),
            trusted_hosts: trusted,
            allow_http: ctx.bool("allowInsecureServiceUrl", false),
            openid_url: ctx.str_or("openIdConfigUrl", OPENID_URL),
            token_url: ctx.str_or("tokenUrl", &format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token")),
        })
    }

    fn is_trusted_service_url(&self, url: &str) -> bool {
        let Ok(u) = reqwest::Url::parse(url.trim()) else { return false };
        if !(u.scheme() == "https" || (self.allow_http && u.scheme() == "http")) {
            return false;
        }
        let host = u.host_str().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        self.trusted_hosts.iter().any(|p| {
            let p = p.trim().trim_end_matches('.').to_ascii_lowercase();
            match p.strip_prefix('*') {
                Some(suffix) if suffix.starts_with('.') => host.ends_with(suffix) && host != suffix[1..],
                _ => !p.is_empty() && host == p,
            }
        })
    }
}

/// `str` with a default, keeping the value untrimmed when set ("" disables).
trait StrOrRaw {
    fn str_or_raw(&self, key: &str, default: &str) -> String;
}

impl StrOrRaw for ChannelContext {
    fn str_or_raw(&self, key: &str, default: &str) -> String {
        match self.value(key) {
            Some(Value::String(s)) => s.trim().to_string(),
            _ => default.to_string(),
        }
    }
}

fn is_webchat(url: &str) -> bool {
    match reqwest::Url::parse(url.trim()).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)) {
        Some(h) => h == WEBCHAT_HOST || h.ends_with(&format!(".{WEBCHAT_HOST}")),
        None => url.to_ascii_lowercase().contains(WEBCHAT_HOST),
    }
}

fn now_secs() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

// ---------------------------------------------------------------------------
// Conversation references

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ConvRef {
    service_url: String,
    conversation_id: String,
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    activity_id: Option<String>,
    #[serde(default)]
    conversation_type: Option<String>,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    updated_at: f64,
}

impl ConvRef {
    fn from_meta(chat_id: &str, t: &Target) -> Option<Self> {
        Some(Self {
            service_url: t.meta_str("serviceUrl")?.to_string(),
            conversation_id: chat_id.to_string(),
            activity_id: t.meta_str("activityId").map(str::to_string),
            conversation_type: t.meta_str("conversationType").map(str::to_string),
            ..Default::default()
        })
    }
}

struct Refs {
    path: PathBuf,
    map: HashMap<String, ConvRef>,
}

impl Refs {
    fn default_path() -> PathBuf {
        punibot_core::config::data_dir().join("msteams").join("conversations.json")
    }

    /// Load, dropping stale or unsupported refs. Refs without a timestamp
    /// (older files) count as fresh.
    fn load(path: PathBuf, cfg: &Cfg) -> Self {
        let raw = std::fs::read(&path).unwrap_or_default();
        let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
        let now = now_secs();
        let map = serde_json::from_slice::<HashMap<String, Value>>(raw)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| {
                let mut r: ConvRef = serde_json::from_value(v).ok()?;
                if r.service_url.trim().is_empty() || r.conversation_id.trim().is_empty() {
                    return None;
                }
                if r.updated_at <= 0.0 {
                    r.updated_at = now;
                }
                Some((k, r))
            })
            .collect();
        let mut refs = Self { path, map };
        if refs.prune(cfg, now) {
            refs.save();
        }
        refs
    }

    fn prune(&mut self, cfg: &Cfg, now: f64) -> bool {
        let stale_before = now - (cfg.ref_ttl_days * 86400) as f64;
        let before = self.map.len();
        self.map.retain(|_, r| {
            let kind = r.conversation_type.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            cfg.is_trusted_service_url(&r.service_url)
                && !(cfg.prune_webchat && is_webchat(&r.service_url))
                && !(cfg.prune_non_personal && !kind.is_empty() && kind != "personal")
                && r.updated_at > 0.0
                && r.updated_at >= stale_before
        });
        self.map.len() != before
    }

    fn save(&self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = self.path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(&self.map).unwrap_or_default();
        if std::fs::write(&tmp, data).is_ok() && std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

// ---------------------------------------------------------------------------
// Inbound text

fn res() -> &'static [Regex; 5] {
    static R: OnceLock<[Regex; 5]> = OnceLock::new();
    R.get_or_init(|| {
        [
            Regex::new(r"(?is)<at\b[^>]*>.*?</at>").unwrap(),
            Regex::new(r"[\s&&[^\r\n]]+").unwrap(),
            Regex::new(r"(?:\r?\n){3,}").unwrap(),
            Regex::new(r"\n\s*\n").unwrap(),
            Regex::new(r"\s+").unwrap(),
        ]
    })
}

fn strip_mentions(text: &str) -> String {
    let [at, spaces, blank, ..] = res();
    let t = at.replace_all(text, " ");
    let t = spaces.replace_all(&t, " ");
    blank.replace_all(&t, "\n\n").trim().to_string()
}

fn unescape(text: &str) -> String {
    let t = text
        .replace("&rsquo;", "’")
        .replace("&rsquo", "’")
        .replace("&lsquo;", "‘")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”");
    punibot_core::tools::web::decode_entities(&t).replace('\u{a0}', " ")
}

fn collapse(s: &str) -> String {
    res()[4].replace_all(s, " ").trim().to_string()
}

fn with_quote(quoted: &str, reply: &str) -> String {
    let (q, r) = (quoted.trim(), reply.trim());
    match (q.is_empty(), r.is_empty()) {
        (false, false) => format!("User is replying to: {q}\nUser reply: {r}"),
        (_, false) => r.to_string(),
        _ => q.to_string(),
    }
}

fn lines_of(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.split('\n').map(str::trim).collect();
    let skip = lines.iter().take_while(|l| l.is_empty()).count();
    lines[skip..].to_vec()
}

/// Teams puts a quoted message before the reply ("Replying to Bob",
/// "Reply wrapper …"); turn it into "User is replying to: …".
fn normalize_reply_quote(text: &str) -> String {
    let cleaned = unescape(text).trim().to_string();
    if cleaned.is_empty() {
        return String::new();
    }
    let nl = cleaned.replace("\r\n", "\n").replace('\r', "\n");
    let lines = lines_of(&nl);
    if lines.len() >= 2 && lines[0].to_lowercase().starts_with("replying to ") {
        let quoted = lines[0].get(12..).unwrap_or("").trim_matches([' ', ':']);
        return with_quote(quoted, lines[1..].join("\n").trim());
    }
    if lines.first().is_some_and(|l| l.starts_with("Reply wrapper")) {
        let body = nl.split_once('\n').map(|(_, b)| b).unwrap_or("").trim_start();
        let parts: Vec<&str> = res()[3].splitn(body, 2).collect();
        if parts.len() == 2 {
            let (q, r) = (collapse(parts[0]), collapse(parts[1]));
            if !q.is_empty() || !r.is_empty() {
                return with_quote(&q, &r);
            }
        }
        let body_lines: Vec<&str> = body.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect();
        if let Some((last, rest)) = body_lines.split_last() {
            let quoted = rest.join(" ");
            if !quoted.trim().is_empty() && !last.is_empty() {
                return with_quote(&quoted, last);
            }
        }
    }
    let compact = collapse(&nl);
    if let Some(rest) = compact.strip_prefix("Reply wrapper ") {
        let rest = rest.trim();
        for boundary in [". ", "! ", "? ", "… "] {
            let Some(idx) = rest.rfind(boundary) else { continue };
            let punct = boundary.chars().next().map(char::len_utf8).unwrap_or(1);
            let quoted = rest[..idx + punct].trim();
            let reply = rest[idx + boundary.len()..].trim();
            if !quoted.is_empty() && !reply.is_empty() && reply.chars().count() <= 160 {
                return with_quote(quoted, reply);
            }
        }
    }
    cleaned
}

fn sanitize_inbound_text(activity: &Value) -> String {
    let text = activity.get("text").and_then(Value::as_str).unwrap_or("");
    let text = unescape(&strip_mentions(text));
    let preview = text.trim().replace("\r\n", "\n").replace('\r', "\n");
    let first = lines_of(&preview).first().copied().unwrap_or("").to_string();
    let quote_wrapper = first.to_lowercase().starts_with("replying to ") || first.starts_with("Reply wrapper");
    let reply_to = activity.get("replyToId").and_then(Value::as_str).unwrap_or("").trim();
    let is_reply = activity.pointer("/channelData/messageType").and_then(Value::as_str) == Some("reply");
    let text = if !reply_to.is_empty() || is_reply || quote_wrapper { normalize_reply_quote(&text) } else { text };
    text.trim().to_string()
}

// ---------------------------------------------------------------------------
// JWT (RS256) verification

fn b64url(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).map_err(|_| "bad base64 in token".to_string())
}

/// Check a Bot Framework JWT against a JWKS document. Returns the claims.
fn verify_jwt(token: &str, jwks: &Value, app_id: &str, now: i64) -> Result<Value, String> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("malformed token".into());
    };
    let header: Value = serde_json::from_slice(&b64url(h)?).map_err(|_| "bad token header")?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err("unsupported token algorithm".into());
    }
    let kid = header.get("kid").and_then(Value::as_str).filter(|k| !k.is_empty()).ok_or("missing token kid")?;
    let key = jwks
        .get("keys")
        .and_then(Value::as_array)
        .and_then(|keys| keys.iter().find(|k| k.get("kid").and_then(Value::as_str) == Some(kid)))
        .ok_or_else(|| format!("signing key not found for kid={kid}"))?;
    let comp = |name: &str| key.get(name).and_then(Value::as_str).ok_or_else(|| format!("key has no {name}")).and_then(b64url);
    let public = ring::signature::RsaPublicKeyComponents { n: comp("n")?, e: comp("e")? };
    public
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, format!("{h}.{p}").as_bytes(), &b64url(s)?)
        .map_err(|_| "bad token signature")?;
    let claims: Value = serde_json::from_slice(&b64url(p)?).map_err(|_| "bad token claims")?;
    if claims.get("iss").and_then(Value::as_str) != Some(ISSUER) {
        return Err("wrong token issuer".into());
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(a)) => a == app_id,
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(app_id)),
        _ => false,
    };
    if !aud_ok {
        return Err("wrong token audience".into());
    }
    let num = |k: &str| claims.get(k).and_then(Value::as_f64).map(|v| v as i64).ok_or_else(|| format!("token has no {k}"));
    if now > num("exp")? + CLOCK_SKEW {
        return Err("token expired".into());
    }
    if now + CLOCK_SKEW < num("nbf")? {
        return Err("token not yet valid".into());
    }
    Ok(claims)
}

// ---------------------------------------------------------------------------
// Driver

pub struct Teams {
    ctx: ChannelContext,
    cfg: Cfg,
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// (openid config, jwks, fetched at)
    keys: tokio::sync::Mutex<Option<(Value, Instant)>>,
    refs: Mutex<Refs>,
}

#[derive(Debug)]
enum TokenError {
    Rejected(String),
    Network(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::Rejected(m) | TokenError::Network(m) => f.write_str(m),
        }
    }
}

async fn fetch_token(http: &reqwest::Client, cfg: &Cfg) -> Result<(String, Duration), TokenError> {
    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", cfg.app_id.as_str()),
        ("client_secret", cfg.app_password.as_str()),
        ("scope", SCOPE),
    ];
    let resp = http.post(&cfg.token_url).form(&form).timeout(Duration::from_secs(30)).send().await.map_err(|e| TokenError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if status == 400 || status == 401 || status == 403 {
        let why = body.get("error_description").or_else(|| body.get("error")).and_then(Value::as_str).unwrap_or("rejected");
        return Err(TokenError::Rejected(format!("Microsoft rejected the app credentials: {}", why.lines().next().unwrap_or(why))));
    }
    let token = body.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty());
    match token {
        Some(t) if status < 300 => Ok((t.to_string(), Duration::from_secs(body.get("expires_in").and_then(Value::as_u64).unwrap_or(3600)))),
        _ => Err(TokenError::Network(format!("token request failed: HTTP {status}"))),
    }
}

impl Teams {
    async fn access_token(&self) -> Result<String, TokenError> {
        let mut cached = self.token.lock().await;
        if let Some((t, exp)) = cached.as_ref() {
            if Instant::now() + Duration::from_secs(60) < *exp {
                return Ok(t.clone());
            }
        }
        let (t, ttl) = fetch_token(&self.ctx.http, &self.cfg).await?;
        *cached = Some((t.clone(), Instant::now() + ttl));
        Ok(t)
    }

    async fn get_json(&self, url: &str) -> Result<Value, String> {
        let resp = self.ctx.http.get(url).timeout(Duration::from_secs(15)).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {} from {url}", resp.status().as_u16()));
        }
        resp.json().await.map_err(|e| e.to_string())
    }

    /// The Bot Framework signing keys (cached for an hour; `force` refetches
    /// when a token names an unknown key and the cache is older than 5 min).
    async fn jwks(&self, force: bool) -> Result<Value, String> {
        let mut cached = self.keys.lock().await;
        if let Some((jwks, at)) = cached.as_ref() {
            let age = at.elapsed();
            if age < KEY_CACHE && !(force && age > Duration::from_secs(300)) {
                return Ok(jwks.clone());
            }
        }
        let openid = self.get_json(&self.cfg.openid_url).await?;
        let uri = openid.get("jwks_uri").and_then(Value::as_str).filter(|u| !u.is_empty()).ok_or("Bot Framework OpenID config has no jwks_uri")?;
        let jwks = self.get_json(uri).await?;
        *cached = Some((jwks.clone(), Instant::now()));
        Ok(jwks)
    }

    async fn validate_auth(&self, auth: &str, activity: &Value) -> Result<(), String> {
        let token = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")).map(str::trim).ok_or("missing bearer token")?;
        if token.is_empty() {
            return Err("empty bearer token".into());
        }
        let now = chrono::Utc::now().timestamp();
        let claims = match verify_jwt(token, &self.jwks(false).await?, &self.cfg.app_id, now) {
            Err(e) if e.starts_with("signing key not found") => verify_jwt(token, &self.jwks(true).await?, &self.cfg.app_id, now)?,
            r => r?,
        };
        let claim_url = claims.get("serviceurl").or_else(|| claims.get("serviceUrl")).and_then(Value::as_str).unwrap_or("").trim();
        let activity_url = activity.get("serviceUrl").and_then(Value::as_str).unwrap_or("").trim();
        if !claim_url.is_empty() && !activity_url.is_empty() && claim_url != activity_url {
            return Err("serviceUrl claim mismatch".into());
        }
        Ok(())
    }

    /// Turn an activity into an inbound message (and remember the
    /// conversation when the sender is allowed).
    fn parse_activity(&self, a: &Value) -> Option<Inbound> {
        if a.get("type").and_then(Value::as_str) != Some("message") {
            return None;
        }
        let s = |p: &str| a.pointer(p).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default().trim().to_string();
        let sender_id = Some(s("/from/aadObjectId")).filter(|v| !v.is_empty()).unwrap_or_else(|| s("/from/id"));
        let (conv_id, service_url, activity_id, conv_type) = (s("/conversation/id"), s("/serviceUrl"), s("/id"), s("/conversation/conversationType"));
        if sender_id.is_empty() || conv_id.is_empty() || service_url.is_empty() {
            return None;
        }
        if !self.cfg.is_trusted_service_url(&service_url) {
            eprintln!("msteams: ignoring activity with untrusted serviceUrl {service_url}");
            return None;
        }
        let bot_id = s("/recipient/id");
        if !bot_id.is_empty() && s("/from/id") == bot_id {
            return None;
        }
        if !conv_type.is_empty() && conv_type != "personal" {
            return None;
        }
        let mut text = sanitize_inbound_text(a);
        if text.is_empty() {
            text = self.cfg.mention_only_response.trim().to_string();
            if text.is_empty() {
                return None;
            }
        }
        if self.ctx.is_allowed(&sender_id) {
            let r = ConvRef {
                service_url: service_url.clone(),
                conversation_id: conv_id.clone(),
                bot_id: Some(bot_id).filter(|v| !v.is_empty()),
                activity_id: Some(activity_id.clone()).filter(|v| !v.is_empty()),
                conversation_type: Some(conv_type.clone()).filter(|v| !v.is_empty()),
                tenant_id: Some(s("/channelData/tenant/id")).filter(|v| !v.is_empty()),
                updated_at: now_secs(),
            };
            let mut refs = self.refs.lock().unwrap();
            refs.map.insert(conv_id.clone(), r);
            refs.prune(&self.cfg, now_secs());
            refs.save();
        }
        let name = s("/from/name");
        Some(Inbound {
            sender_id,
            sender_name: Some(name).filter(|n| !n.is_empty()),
            chat_id: conv_id,
            text,
            is_dm: true,
            meta: json!({ "serviceUrl": service_url, "activityId": activity_id, "conversationType": if conv_type.is_empty() { "personal".to_string() } else { conv_type } }),
            ..Default::default()
        })
    }

    async fn handle(self: Arc<Self>, req: webhook::Request) -> webhook::Response {
        if req.path != self.cfg.path {
            return webhook::Response::text(404, "not found");
        }
        if req.method != "POST" {
            return webhook::Response::text(405, "method not allowed");
        }
        let Ok(activity) = serde_json::from_slice::<Value>(if req.body.is_empty() { b"{}" } else { &req.body }) else {
            return webhook::Response::text(400, "invalid JSON");
        };
        if self.cfg.validate_auth {
            if let Err(e) = self.validate_auth(req.header("authorization").unwrap_or(""), &activity).await {
                eprintln!("msteams: inbound auth failed: {e}");
                return webhook::Response::json(401, &json!({ "error": "unauthorized" }));
            }
        }
        if let Some(msg) = self.parse_activity(&activity) {
            let me = self.clone();
            tokio::spawn(async move {
                let ch: Arc<dyn Channel> = me.clone();
                me.ctx.receive(ch, msg).await;
            });
        }
        webhook::Response::json(200, &json!({}))
    }

    /// Where to post for a chat: the stored reference, else the target's meta.
    fn route(&self, target: &Target) -> Result<ConvRef, SendError> {
        let stored = self.refs.lock().unwrap().map.get(&target.chat_id).cloned();
        let r = stored.or_else(|| ConvRef::from_meta(&target.chat_id, target)).ok_or_else(|| {
            SendError::fatal(format!("No Teams conversation reference for {}; the user must message the bot first.", target.chat_id))
        })?;
        if !self.cfg.is_trusted_service_url(&r.service_url) {
            return Err(SendError::fatal(format!("Untrusted Teams serviceUrl for {}", target.chat_id)));
        }
        Ok(r)
    }

    async fn post_activity(&self, r: &ConvRef, reply_to: Option<&str>, body: &Value) -> Result<(), SendError> {
        let token = self.access_token().await.map_err(|e| match e {
            TokenError::Rejected(m) => SendError::fatal(m),
            TokenError::Network(m) => SendError::retry(m),
        })?;
        let mut url = format!("{}/v3/conversations/{}/activities", r.service_url.trim_end_matches('/'), urlencoding::encode(&r.conversation_id));
        if let Some(id) = reply_to {
            url.push('/');
            url.push_str(&urlencoding::encode(id));
        }
        let resp = self.ctx.http.post(&url).bearer_auth(token).json(body).timeout(Duration::from_secs(30)).send().await?;
        let status = resp.status().as_u16();
        if status == 401 {
            *self.token.lock().await = None;
            return Err(SendError::retry("Teams rejected the bot token"));
        }
        if status >= 300 {
            let text = resp.text().await.unwrap_or_default();
            return Err(SendError::from_status(status, format!("Teams send failed: HTTP {status} {}", text.chars().take(300).collect::<String>())));
        }
        Ok(())
    }

    fn touch(&self, chat_id: &str) {
        let mut refs = self.refs.lock().unwrap();
        let now = now_secs();
        let interval = self.cfg.touch_interval as f64;
        let Some(r) = refs.map.get_mut(chat_id) else { return };
        if interval > 0.0 && r.updated_at > 0.0 && now - r.updated_at < interval {
            return;
        }
        r.updated_at = now;
        refs.save();
    }
}

#[async_trait]
impl Channel for Teams {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let listener = webhook::bind_again(&self.cfg.host, self.cfg.port).await?;
        if !self.cfg.validate_auth {
            eprintln!("msteams: inbound auth validation is OFF; anyone who knows the URL can post as any user");
        }
        let me = self.clone();
        let mut s2 = stop.clone();
        let server = tokio::spawn(webhook::serve(
            listener,
            MAX_BODY,
            move |req| me.clone().handle(req),
            async move { s2.wait().await },
        ));
        let mut attempt = 0;
        loop {
            match self.access_token().await {
                Ok(_) => break,
                Err(TokenError::Rejected(m)) => {
                    server.abort();
                    return Err(m);
                }
                Err(TokenError::Network(m)) => {
                    self.ctx.set_reconnecting(&format!("Cannot reach Microsoft login: {m}. Retrying."));
                    if !stop.sleep(util::backoff(attempt)).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        }
        self.ctx.set_connected(Some(format!("app {} on {}:{}{}", self.cfg.app_id, self.cfg.host, self.cfg.port, self.cfg.path)));
        stop.wait().await;
        let _ = server.await;
        Ok(())
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let r = self.route(&msg.target)?;
        let mut body = msg.text.trim().to_string();
        let left_out: Vec<_> = msg.media.iter().map(|p| (p.as_path(), "PUNI cannot send files to Teams".to_string())).collect();
        if body.is_empty() && msg.buttons.is_empty() && !left_out.is_empty() {
            return Err(SendError::without_files(&left_out, false));
        }
        if !msg.buttons.is_empty() {
            let rows: Vec<String> = msg.buttons.iter().map(|row| row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")).collect();
            body.push_str(&format!("\n\n{}", rows.join("\n")));
        }
        let reply_to = r.activity_id.as_deref().filter(|_| self.cfg.reply_in_thread);
        for piece in text::split_message(&body, MAX_TEXT, false) {
            let mut activity = json!({ "type": "message", "text": if piece.trim().is_empty() { " ".to_string() } else { piece } });
            if let Some(id) = reply_to {
                activity["replyToId"] = json!(id);
            }
            self.post_activity(&r, reply_to, &activity).await?;
        }
        self.touch(&msg.target.chat_id);
        if left_out.is_empty() { Ok(()) } else { Err(SendError::without_files(&left_out, true)) }
    }

    async fn turn_started(&self, target: &Target) {
        if let Ok(r) = self.route(target) {
            let _ = self.post_activity(&r, None, &json!({ "type": "typing" })).await;
        }
    }
}

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "msteams"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Cfg::from_ctx(&ctx)?;
        let refs = Refs::load(Refs::default_path(), &cfg);
        Ok(Arc::new(Teams { ctx, cfg, token: Default::default(), keys: Default::default(), refs: Mutex::new(refs) }))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Cfg::from_ctx(ctx)?;
        fetch_token(&ctx.http, &cfg).await.map_err(|e| e.to_string())?;
        Ok(format!("bot {} (token OK; messaging endpoint: https://<your public host>{})", cfg.app_id, cfg.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Cfg {
        Cfg {
            app_id: "app-id".into(),
            app_password: "secret".into(),
            host: "127.0.0.1".into(),
            port: 3978,
            path: "/api/messages".into(),
            reply_in_thread: true,
            mention_only_response: "Hi — what can I help with?".into(),
            validate_auth: true,
            ref_ttl_days: 30,
            prune_webchat: true,
            prune_non_personal: true,
            touch_interval: 300,
            trusted_hosts: DEFAULT_TRUSTED.iter().map(|s| s.to_string()).collect(),
            allow_http: false,
            openid_url: OPENID_URL.into(),
            token_url: String::new(),
        }
    }

    fn sign(claims: &Value, kid: &str) -> (String, Value) {
        let key = ring::signature::RsaKeyPair::from_pkcs8(include_bytes!("test_key.pk8")).unwrap();
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let signing_input = format!("{}.{}", enc(json!({ "alg": "RS256", "kid": kid, "typ": "JWT" }).to_string().as_bytes()), enc(claims.to_string().as_bytes()));
        let mut sig = vec![0u8; key.public().modulus_len()];
        key.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), signing_input.as_bytes(), &mut sig).unwrap();
        let comp: ring::signature::RsaPublicKeyComponents<Vec<u8>> = key.public().into();
        let jwks = json!({ "keys": [{ "kty": "RSA", "kid": kid, "n": enc(&comp.n), "e": enc(&comp.e) }] });
        (format!("{signing_input}.{}", enc(&sig)), jwks)
    }

    fn claims(now: i64) -> Value {
        json!({ "iss": ISSUER, "aud": "app-id", "exp": now + 600, "nbf": now - 10, "serviceurl": "https://smba.trafficmanager.net/amer/" })
    }

    #[test]
    fn jwt_signature_issuer_audience_and_expiry() {
        let now = chrono::Utc::now().timestamp();
        let (token, jwks) = sign(&claims(now), "k1");
        assert!(verify_jwt(&token, &jwks, "app-id", now).is_ok());
        assert!(verify_jwt(&token, &jwks, "other-app", now).unwrap_err().contains("audience"));
        assert!(verify_jwt(&token, &jwks, "app-id", now + 2000).unwrap_err().contains("expired"));
        assert!(verify_jwt(&token, &json!({ "keys": [] }), "app-id", now).unwrap_err().contains("signing key not found"));
        // Tampered claims break the signature.
        let parts: Vec<&str> = token.split('.').collect();
        let mut c = claims(now);
        c["aud"] = json!(["app-id"]);
        let forged = format!("{}.{}.{}", parts[0], base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(c.to_string()), parts[2]);
        assert!(verify_jwt(&forged, &jwks, "app-id", now).unwrap_err().contains("signature"));
        let mut c = claims(now);
        c["iss"] = json!("https://evil.example");
        let (t2, jwks2) = sign(&c, "k1");
        assert!(verify_jwt(&t2, &jwks2, "app-id", now).unwrap_err().contains("issuer"));
        let mut c = claims(now);
        c.as_object_mut().unwrap().remove("nbf");
        let (t3, jwks3) = sign(&c, "k1");
        assert!(verify_jwt(&t3, &jwks3, "app-id", now).unwrap_err().contains("nbf"));
        assert!(verify_jwt("a.b", &jwks, "app-id", now).is_err());
    }

    #[test]
    fn trusted_service_urls_cover_teams_clouds() {
        let c = cfg();
        assert!(c.is_trusted_service_url("https://smba.trafficmanager.net/amer/"));
        assert!(c.is_trusted_service_url("https://smba.infra.gcc.teams.microsoft.com/amer/"));
        assert!(c.is_trusted_service_url("https://smba.infra.dod.teams.microsoft.us/amer/"));
        assert!(c.is_trusted_service_url("https://westus-api.botframework.com/"));
        assert!(!c.is_trusted_service_url("https://botframework.com/"));
        assert!(!c.is_trusted_service_url("http://smba.trafficmanager.net/amer/"));
        assert!(!c.is_trusted_service_url("https://smba.trafficmanager.net.evil.example/"));
    }

    #[test]
    fn mentions_and_entities() {
        assert_eq!(strip_mentions("<at>Nanobot</at> hello"), "hello");
        assert_eq!(strip_mentions("hi <at>Some Bot</at> there"), "hi there");
        assert_eq!(sanitize_inbound_text(&json!({ "text": "<at>Nanobot</at> normal inline message" })), "normal inline message");
        assert_eq!(sanitize_inbound_text(&json!({ "text": "Hello&nbsp;from&nbsp;Teams" })), "Hello from Teams");
    }

    #[test]
    fn reply_quote_shapes() {
        assert_eq!(
            sanitize_inbound_text(&json!({ "text": "Reply wrapper \r\nQuoted prior message\r\n\r\nThis is a reply with quote test" })),
            "User is replying to: Quoted prior message\nUser reply: This is a reply with quote test"
        );
        assert_eq!(
            sanitize_inbound_text(&json!({ "text": "Replying to Bob Smith\nactual reply text", "replyToId": "p", "channelData": { "messageType": "reply" } })),
            "User is replying to: Bob Smith\nUser reply: actual reply text"
        );
        assert_eq!(
            sanitize_inbound_text(&json!({ "text": "Reply wrapper Got it. I’ll watch for the exact text reply with quote test and then inspect that turn specifically. Reply with quote test", "replyToId": "p" })),
            "User is replying to: Got it. I’ll watch for the exact text reply with quote test and then inspect that turn specifically.\nUser reply: Reply with quote test"
        );
        let text = "Normal message ending with Reply with quote test";
        assert_eq!(normalize_reply_quote(text), text);
        assert_eq!(
            sanitize_inbound_text(&json!({ "text": "Reply wrapper\r\nUnderstood — next • I&rsquo…\r\n\r\nThis is a reply with quote", "replyToId": "p" })),
            "User is replying to: Understood — next • I’…\nUser reply: This is a reply with quote"
        );
    }

    #[test]
    fn refs_prune_stale_untrusted_webchat_and_group() {
        let dir = std::env::temp_dir().join(format!("punibot-msteams-refs-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("conversations.json");
        std::fs::create_dir_all(&dir).unwrap();
        let now = now_secs();
        let r = |url: &str, kind: &str, at: f64| json!({ "service_url": url, "conversation_id": "c", "conversation_type": kind, "updated_at": at });
        let data = json!({
            "good": r("https://smba.trafficmanager.net/amer/", "personal", now),
            "legacy": { "service_url": "https://smba.trafficmanager.net/amer/", "conversation_id": "c" },
            "stale": r("https://smba.trafficmanager.net/amer/", "personal", now - 40.0 * 86400.0),
            "webchat": r("https://webchat.botframework.com/", "personal", now),
            "group": r("https://smba.trafficmanager.net/amer/", "groupChat", now),
            "evil": r("https://evil.example/", "personal", now),
        });
        std::fs::write(&path, data.to_string()).unwrap();
        let refs = Refs::load(path.clone(), &cfg());
        let mut keys: Vec<_> = refs.map.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["good", "legacy"]);
        let saved: HashMap<String, Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.len(), 2);
        let mut c = cfg();
        c.prune_webchat = false;
        c.prune_non_personal = false;
        std::fs::write(&path, data.to_string()).unwrap();
        assert_eq!(Refs::load(path, &c).map.len(), 4);
    }
}
