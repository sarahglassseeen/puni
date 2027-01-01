//! Linear Agent Sessions (port of nanobot's `channels/linear/`).
//!
//! An OAuth app (`actor=app`) is installed into one or more workspaces with
//! Settings → Sign in (PKCE; Linear redirects the browser to
//! `publicBaseUrl` + `oauthCallbackPath`). When someone @mentions or
//! delegates to the app, Linear posts an `AgentSessionEvent` to
//! `publicBaseUrl` + `webhookPath`; the local listener (`host`:`port`,
//! default `0.0.0.0:3979`) checks the `Linear-Signature` HMAC and the
//! timestamp, queues the event in `<data>/linear/state.json` and answers at
//! once. Replies are Agent Activities: `thought` (progress), `action` (tool
//! calls), `response` (the answer), `elicitation` (buttons).
//!
//! Access: an explicit per-member choice stored for the workspace, else
//! `allowFrom` (`*` or Linear user ids) or pairing; admitted senders must
//! still be active members of a team the app can see.
//!
//! Hidden settings for tests: `apiBaseUrl` (default `https://api.linear.app`),
//! `authorizeUrl`.

pub mod client;
pub mod oauth;
pub mod state;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use punibot_core::channels::{
    async_trait, Channel, ChannelContext, ChannelFactory, ChannelState, Inbound, Login, LoginStep, OutKind, Outbound, SendError, Stop, Target,
};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::webhook::{self, Request, Response};
use crate::util;
use client::{ApiError, Client, MAX_DOWNLOAD_BYTES};
use state::{now, Store};

const MAX_WEBHOOK_BYTES: usize = 1024 * 1024;
const MAX_WEBHOOK_AGE: f64 = 60.0;
const MAX_PROMPT_ATTACHMENTS: usize = 10;
/// How long a sign-in waits for the port of its callback.
const PORT_WAIT: Duration = Duration::from_secs(3);
const WEBHOOK_TYPES: &[&str] = &["AgentSessionEvent", "OAuthApp", "OAuthAuthorization", "PermissionChange"];

// ---------------------------------------------------------------------------
// Settings

#[derive(Debug, Clone)]
pub struct Cfg {
    pub client_id: String,
    pub client_secret: String,
    pub webhook_secret: String,
    pub public_base_url: String,
    pub host: String,
    pub port: u16,
    pub webhook_path: String,
    pub callback_path: String,
    pub api_base: String,
    pub authorize_url: String,
}

fn url_path(ctx: &ChannelContext, key: &str, default: &str) -> Result<String, String> {
    let p = ctx.str_or(key, default);
    if !p.starts_with('/') || p.contains('?') || p.contains('#') {
        return Err(format!("{key} must be an absolute URL path without a query or fragment"));
    }
    let p = p.trim_end_matches('/');
    Ok(if p.is_empty() { "/".into() } else { p.to_string() })
}

/// The externally reachable HTTPS origin Linear calls.
pub fn validate_public_base_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let bad = || "publicBaseUrl must be an HTTPS origin, for example https://bot.example.com".to_string();
    let u = reqwest::Url::parse(raw).map_err(|_| bad())?;
    if u.scheme() != "https" || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() {
        return Err(bad());
    }
    if u.path() != "/" || u.query().is_some() || u.fragment().is_some() {
        return Err("publicBaseUrl must not include a path, query, or fragment".into());
    }
    let host = u.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return Err("publicBaseUrl must be public; localhost is not accepted by Linear".into());
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if punibot_core::tools::web::is_private(ip, &[]) {
            return Err("publicBaseUrl must not use a private or loopback IP address".into());
        }
    }
    Ok(raw.trim_end_matches('/').to_string())
}

impl Cfg {
    pub fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let public = ctx.str("publicBaseUrl");
        let cfg = Self {
            client_id: ctx.str("clientId"),
            client_secret: ctx.str_raw("clientSecret").trim().to_string(),
            webhook_secret: ctx.str_raw("webhookSigningSecret").trim().to_string(),
            public_base_url: if public.is_empty() { public } else { validate_public_base_url(&public)? },
            host: ctx.str_or("host", "0.0.0.0"),
            port: u16::try_from(ctx.int("port", 3979)).ok().filter(|p| *p > 0).ok_or("port must be 1-65535")?,
            webhook_path: url_path(ctx, "webhookPath", "/linear/webhook")?,
            callback_path: url_path(ctx, "oauthCallbackPath", "/linear/oauth/callback")?,
            api_base: ctx.str_or("apiBaseUrl", "https://api.linear.app"),
            authorize_url: ctx.str_or("authorizeUrl", oauth::AUTHORIZE_URL),
        };
        if cfg.webhook_path == cfg.callback_path {
            return Err("Linear webhookPath and oauthCallbackPath must be different".into());
        }
        Ok(cfg)
    }

    pub fn validate_runtime(&self) -> Result<(), String> {
        let missing: Vec<&str> = [
            ("clientId", &self.client_id),
            ("clientSecret", &self.client_secret),
            ("webhookSigningSecret", &self.webhook_secret),
            ("publicBaseUrl", &self.public_base_url),
        ]
        .iter()
        .filter(|(_, v)| v.trim().is_empty())
        .map(|(k, _)| *k)
        .collect();
        if missing.is_empty() { Ok(()) } else { Err(format!("Missing Linear setting(s): {}", missing.join(", "))) }
    }

    pub fn redirect_uri(&self) -> String {
        format!("{}{}", self.public_base_url.trim_end_matches('/'), self.callback_path)
    }

    pub fn webhook_url(&self) -> String {
        format!("{}{}", self.public_base_url.trim_end_matches('/'), self.webhook_path)
    }
}

// ---------------------------------------------------------------------------
// Webhook verification

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// `webhookTimestamp`: seconds or milliseconds (number or string), or ISO 8601.
fn webhook_timestamp(v: &Value) -> Option<f64> {
    let secs = |t: f64| if t > 10_000_000_000.0 { t / 1000.0 } else { t };
    match v {
        Value::Number(n) => n.as_f64().map(secs),
        Value::String(s) if !s.is_empty() => match s.parse::<f64>() {
            Ok(t) => Some(secs(t)),
            Err(_) => chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis() as f64 / 1000.0),
        },
        _ => None,
    }
}

/// Check a webhook request. `Ok(None)`: a valid event type we ignore.
fn verify_webhook(cfg: &Cfg, req: &Request, now: f64) -> Result<Option<(String, Value)>, (u16, &'static str)> {
    if req.body.is_empty() {
        return Err((400, "invalid content length"));
    }
    let sig = req.header("linear-signature").unwrap_or("").trim().to_ascii_lowercase();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, cfg.webhook_secret.as_bytes());
    let sig_ok = hex_decode(&sig).is_some_and(|s| ring::hmac::verify(&key, &req.body, &s).is_ok());
    if !sig_ok {
        return Err((401, "invalid signature"));
    }
    let delivery = req.header("linear-delivery").unwrap_or("").trim().to_string();
    if delivery.is_empty() || delivery.len() > 200 {
        return Err((400, "missing delivery id"));
    }
    let payload: Value = serde_json::from_slice(&req.body).map_err(|_| (400, "invalid JSON"))?;
    if !payload.is_object() {
        return Err((400, "webhook body must be an object"));
    }
    match payload.get("webhookTimestamp").and_then(webhook_timestamp) {
        Some(t) if (now - t).abs() <= MAX_WEBHOOK_AGE => {}
        _ => return Err((401, "stale webhook")),
    }
    if !payload.get("type").and_then(Value::as_str).is_some_and(|t| WEBHOOK_TYPES.contains(&t)) {
        return Ok(None);
    }
    if payload.get("oauthClientId").and_then(Value::as_str) != Some(cfg.client_id.as_str()) {
        return Err((403, "webhook belongs to another OAuth app"));
    }
    Ok(Some((delivery, payload)))
}

// ---------------------------------------------------------------------------
// Event text

fn text_from_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Object(m) => ["body", "text", "prompt", "content"].iter().map(|k| m.get(*k).map(text_from_value).unwrap_or_default()).find(|t| !t.is_empty()).unwrap_or_default(),
        Value::Array(a) => a.iter().map(text_from_value).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// "Current Linear issue:" + the issue's fields as JSON (Python's spacing).
fn issue_context(session: &Value) -> String {
    let issue = session.get("issue").filter(|v| v.is_object()).cloned().unwrap_or(json!({}));
    let mut fields = Vec::new();
    for (key, limit) in [("id", 200), ("identifier", 200), ("title", 500), ("url", 2048), ("description", 12000)] {
        let v = issue.get(key).filter(|v| v.as_str().is_some_and(|s| !s.is_empty())).or(if key == "id" { session.get("issueId") } else { None });
        if let Some(s) = v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let s: String = s.chars().take(limit).collect();
            fields.push(format!("{}: {}", json!(key), json!(s)));
        }
    }
    if fields.is_empty() { String::new() } else { format!("Current Linear issue:\n{{{}}}", fields.join(", ")) }
}

fn prompt_text(payload: &Value, session: &Value, activity: &Value, action: &str, issue_ctx: &str) -> String {
    let text = if action == "created" {
        let ctx = payload.get("promptContext").map(text_from_value).unwrap_or_default();
        if !ctx.is_empty() {
            return ctx;
        }
        session.get("comment").map(text_from_value).unwrap_or_default()
    } else {
        let v = activity.get("body").filter(|v| !v.is_null() && v.as_str() != Some("")).or(activity.get("content"));
        let t = v.map(text_from_value).filter(|t| !t.is_empty()).or_else(|| session.get("comment").map(text_from_value)).unwrap_or_default();
        // Slash commands are passed on without the issue context.
        if t.is_empty() || t.starts_with('/') {
            return t;
        }
        t
    };
    [issue_ctx, text.as_str()].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("\n\n")
}

fn res() -> &'static [Regex; 5] {
    static R: OnceLock<[Regex; 5]> = OnceLock::new();
    R.get_or_init(|| {
        [
            Regex::new(r"!?\[([^\]]*)\]\((https://uploads\.linear\.app/[^)\s]+)\)").unwrap(),
            Regex::new(r#"https://uploads\.linear\.app/[^\s<>"')\]]+"#).unwrap(),
            Regex::new(r"(?i)\b(authorization\s*[:=]\s*(?:bearer\s+)?)[^\s,;]+").unwrap(),
            Regex::new(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]+").unwrap(),
            Regex::new(r"(?i)(\b(?:[a-z0-9]+[._-])*(?:api[._ -]?key|cookie|credential|password|secret|token)\s*[:=]\s*)[^\s,;]+").unwrap(),
        ]
    })
}

/// Whether these words empty the conversation (`commands::channel_command`).
fn begins_anew(text: &str) -> bool {
    let command = text.split_whitespace().next().and_then(|c| c.split('@').next()).unwrap_or("");
    command.eq_ignore_ascii_case("/new") || command.eq_ignore_ascii_case("/reset")
}

fn redact(text: &str) -> String {
    let mut t = text.to_string();
    for re in &res()[2..] {
        t = re.replace_all(&t, "${1}[redacted]").into_owned();
    }
    t
}

fn display_tool_name(name: &str) -> String {
    let words: Vec<String> = name
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| {
            if matches!(w.to_lowercase().as_str(), "api" | "mcp" | "url") {
                w.to_uppercase()
            } else {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect()).unwrap_or_default()
            }
        })
        .collect();
    if words.is_empty() { "Tool".into() } else { words.join(" ") }
}

/// `read_file("notes.md")` → action activity content.
fn tool_hint_content(line: &str) -> Value {
    let line = line.trim();
    let (name, param) = match line.split_once('(') {
        Some((n, rest)) => (n, rest.strip_suffix(')').unwrap_or(rest).trim_matches('"')),
        None => (line, ""),
    };
    let param: String = redact(param).chars().take(2000).collect();
    json!({ "type": "action", "action": display_tool_name(name), "parameter": param })
}

fn markdown_label(s: &str) -> String {
    let s = if s.is_empty() { "attachment" } else { s };
    s.replace('\\', "\\\\").replace('[', "\\[").replace(']', "\\]")
}

fn markdown_target(s: &str) -> String {
    s.replace('\\', "%5C").replace(' ', "%20").replace('(', "%28").replace(')', "%29").replace('\r', "%0D").replace('\n', "%0A")
}

fn download_filename(url: &str, label: &str, ctype: &str, index: usize) -> String {
    let base = |s: &str| s.rsplit(['/', '\\']).next().unwrap_or("").to_string();
    let mut name = base(label);
    if name.is_empty() {
        name = reqwest::Url::parse(url).ok().map(|u| base(u.path())).unwrap_or_default();
    }
    if name.is_empty() {
        name = format!("attachment-{}", index + 1);
    }
    if !name.contains('.') {
        name.push_str(match ctype {
            "image/png" => ".png",
            "image/jpeg" => ".jpg",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            "application/pdf" => ".pdf",
            "text/plain" => ".txt",
            _ => ".bin",
        });
    }
    name.chars().take(180).collect()
}

// ---------------------------------------------------------------------------
// Driver

#[derive(Debug)]
enum Fail {
    /// Malformed or unsupported: dropped.
    Payload(String),
    Api(ApiError),
}

impl From<ApiError> for Fail {
    fn from(e: ApiError) -> Self {
        Fail::Api(e)
    }
}

fn to_send_error(e: ApiError) -> SendError {
    SendError { retryable: e.retryable, retry_after: e.retry_after.map(|s| Duration::from_secs_f64(s.clamp(0.0, 3600.0))), message: e.message }
}

fn required<'a>(v: &'a Value, key: &str) -> Result<&'a str, Fail> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| Fail::Payload(format!("missing {key}")))
}

pub struct Linear {
    ctx: ChannelContext,
    cfg: Cfg,
    client: Client,
    store: Store,
    notify: tokio::sync::Notify,
    /// agent session id → route (organization, session, …) for sends
    /// without stored target metadata.
    routes: Mutex<HashMap<String, Value>>,
    /// agent session id → the issue context last given to the model.
    issue_contexts: Mutex<HashMap<String, String>>,
}

fn capped_insert<V>(m: &Mutex<HashMap<String, V>>, k: String, v: V) {
    let mut m = m.lock().unwrap();
    if m.len() >= 1000 && !m.contains_key(&k) {
        if let Some(old) = m.keys().next().cloned() {
            m.remove(&old);
        }
    }
    m.insert(k, v);
}

impl Linear {
    fn new(ctx: ChannelContext, cfg: Cfg, store: Store) -> Self {
        let client = Client::new(ctx.http.clone(), cfg.clone(), store.clone());
        Self { ctx, cfg, client, store, notify: Default::default(), routes: Default::default(), issue_contexts: Default::default() }
    }

    fn member_allowed(&self, org: &str, user: &str) -> bool {
        match self.store.installation(org) {
            Some(i) if i.oauth_client_id == self.cfg.client_id => {}
            _ => return false,
        }
        self.store.member_access(&self.cfg.client_id, org, user).unwrap_or_else(|| self.ctx.is_allowed(user))
    }

    async fn handle(self: Arc<Self>, req: Request) -> Response {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", p) if p == self.cfg.callback_path => oauth::callback(&req),
            ("GET", "/linear/health") => Response::json(200, &json!({ "ok": true })),
            ("POST", p) if p == self.cfg.webhook_path => match verify_webhook(&self.cfg, &req, now()) {
                Err((status, why)) => {
                    eprintln!("linear: rejected webhook: {why}");
                    Response::text(status, why)
                }
                Ok(None) => Response::json(200, &json!({ "ok": true, "ignored": true })),
                Ok(Some((delivery, payload))) => match self.store.enqueue_webhook(&delivery, payload) {
                    Ok(_) => {
                        self.notify.notify_one();
                        Response::json(200, &json!({ "ok": true }))
                    }
                    Err(e) => {
                        eprintln!("linear: cannot queue webhook: {e}");
                        Response::text(500, "webhook persistence failed")
                    }
                },
            },
            _ => Response::text(404, "not found"),
        }
    }

    async fn process_queued(self: &Arc<Self>, ev: state::Queued) {
        match self.process_webhook(&ev.delivery_id, &ev.payload).await {
            Ok(()) => self.store.complete_webhook(&ev.delivery_id),
            Err(Fail::Payload(why)) => {
                eprintln!("linear: dropping webhook {}: {why}", ev.delivery_id);
                self.store.complete_webhook(&ev.delivery_id);
            }
            Err(Fail::Api(e)) if e.retryable => {
                eprintln!("linear: webhook {} failed, will retry: {e}", ev.delivery_id);
                self.store.retry_webhook(&ev.delivery_id, &e.message, e.retry_after);
            }
            Err(Fail::Api(e)) => {
                eprintln!("linear: webhook {} failed: {e}", ev.delivery_id);
                self.store.complete_webhook(&ev.delivery_id);
            }
        }
    }

    fn lifecycle(&self, payload: &Value) -> Result<(), Fail> {
        let action = payload.get("action").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let org = payload.get("organizationId").and_then(Value::as_str).unwrap_or("").trim();
        if org.is_empty() || !matches!(action.as_str(), "remove" | "removed" | "revoke" | "revoked") {
            return Ok(());
        }
        // The action's own time (not the delivery time) against the latest grant.
        let created = payload
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .ok_or_else(|| Fail::Payload("Linear revocation is missing a valid createdAt".into()))?;
        if self.store.delete_installation(org, Some(&self.cfg.client_id), Some(created.timestamp_millis() as f64 / 1000.0)).unwrap_or(false) {
            eprintln!("linear: removed revoked workspace installation {org}");
        }
        Ok(())
    }

    async fn activity(&self, route: &Value, content: Value, ephemeral: bool) -> Result<(), ApiError> {
        let org = route.get("organization_id").and_then(Value::as_str).unwrap_or("");
        let session = route.get("agent_session_id").and_then(Value::as_str).unwrap_or("");
        self.client.create_activity(org, session, content, ephemeral, None, None).await
    }

    async fn process_webhook(self: &Arc<Self>, delivery: &str, payload: &Value) -> Result<(), Fail> {
        let ty = payload.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(ty, "OAuthApp" | "OAuthAuthorization" | "PermissionChange") {
            return self.lifecycle(payload);
        }
        if ty != "AgentSessionEvent" {
            return Err(Fail::Payload("unsupported event type".into()));
        }
        let action = required(payload, "action")?;
        if action != "created" && action != "prompted" {
            return Ok(());
        }
        let session = payload.get("agentSession").filter(|v| v.is_object()).ok_or_else(|| Fail::Payload("missing agentSession".into()))?;
        let session_id = required(session, "id")?.to_string();
        let org = required(payload, "organizationId")?.to_string();
        if session.get("organizationId").and_then(Value::as_str).is_some_and(|o| o != org) {
            return Err(Fail::Payload("organization mismatch".into()));
        }
        let inst = self.store.installation(&org).filter(|i| i.oauth_client_id == self.cfg.client_id).ok_or_else(|| Fail::Payload("organization is not installed".into()))?;
        let activity = payload.get("agentActivity").filter(|v| v.is_object()).cloned().unwrap_or(json!({}));
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        if s(&activity, "userId") == inst.app_user_id {
            return Ok(());
        }
        let signal = s(&activity, "signal");
        let sender = Some(s(&activity, "userId")).filter(|v| !v.is_empty()).unwrap_or_else(|| s(session, "creatorId"));
        if sender.is_empty() {
            return Err(Fail::Payload("missing sender identity".into()));
        }
        let issue_ctx = issue_context(session);
        let prompt = prompt_text(payload, session, &activity, action, &issue_ctx);
        let mut content = if signal == "stop" { "/stop".to_string() } else { prompt.clone() };
        if content.is_empty() && matches!(signal.as_str(), "auth" | "continue" | "select") {
            content = activity.get("signalMetadata").map(text_from_value).filter(|t| !t.is_empty()).unwrap_or_else(|| format!("Linear agent signal: {signal}"));
        }
        if content.is_empty() {
            return Ok(());
        }
        let issue_id = Some(s(session, "issueId")).filter(|v| !v.is_empty()).unwrap_or_else(|| session.pointer("/issue/id").and_then(Value::as_str).unwrap_or("").to_string());
        let route = json!({
            "organization_id": org, "agent_session_id": session_id, "issue_id": issue_id,
            "comment_id": s(session, "commentId"), "app_user_id": inst.app_user_id, "action": action,
            "signal": signal, "delivery_id": delivery,
        });
        capped_insert(&self.routes, session_id.clone(), route.clone());
        if self.store.member_access(&self.cfg.client_id, &org, &sender) == Some(false) {
            let body = "Access is disabled. Ask the punibot owner to enable your access.";
            self.activity(&route, json!({ "type": "response", "body": body }), false).await?;
            return Ok(());
        }
        let allowed = self.member_allowed(&org, &sender);
        let member = if allowed { self.client.list_members(&org, Some(&sender)).await? } else { Vec::new() };
        if allowed && member.is_empty() {
            return Err(Fail::Payload("sender is not active in an accessible Linear team".into()));
        }
        let session_key = format!("linear:{org}:{session_id}");
        let mut inbound = Inbound {
            sender_id: sender,
            sender_name: member.first().and_then(|m| m["name"].as_str()).map(str::to_string),
            chat_id: session_id.clone(),
            is_dm: true,
            authorized: Some(allowed),
            session_key: Some(session_key.clone()),
            meta: route.clone(),
            ..Default::default()
        };
        if signal == "stop" {
            if allowed {
                inbound.text = content;
                let ch: Arc<dyn Channel> = self.clone();
                self.ctx.receive(ch, inbound).await;
            }
            return Ok(());
        }
        let mut context_delivered = false;
        if allowed {
            self.activity(&route, json!({ "type": "thought", "body": "Starting…" }), true).await?;
            let (media, warnings) = self.download_prompt_media(&org, &content, delivery).await;
            inbound.media = media;
            if !issue_ctx.is_empty() && !prompt.is_empty() && !content.starts_with('/') {
                // (Nothing is left of what was told there when the owner has deleted the chat.)
                let empty = self.ctx.state.db.lock().unwrap().count_messages(&session_key).is_ok_and(|n| n == 0);
                if !empty && self.issue_contexts.lock().unwrap().get(&session_id) == Some(&issue_ctx) {
                    content = prompt_text(payload, session, &activity, action, "");
                }
                context_delivered = true;
            }
            if !warnings.is_empty() {
                content = std::iter::once(content).chain(warnings).collect::<Vec<_>>().join("\n\n");
            }
        }
        let anew = begins_anew(&content);
        inbound.text = content;
        let ch: Arc<dyn Channel> = self.clone();
        let heard = self.ctx.receive(ch, inbound).await;
        if context_delivered {
            capped_insert(&self.issue_contexts, session_id, issue_ctx);
        } else if anew && heard {
            // The issue is gone with the rest: the next message tells it again.
            self.issue_contexts.lock().unwrap().remove(&session_id);
        }
        Ok(())
    }

    /// Download `uploads.linear.app` files linked in a prompt (at most 10,
    /// 40 MB in total). Returns the files and notes for the ones skipped.
    async fn download_prompt_media(&self, org: &str, content: &str, delivery: &str) -> (Vec<PathBuf>, Vec<String>) {
        let [md, bare, ..] = res();
        let labels: HashMap<String, String> = md.captures_iter(content).map(|c| (c[2].to_string(), c[1].trim().to_string())).collect();
        let mut urls: Vec<String> = Vec::new();
        for m in bare.find_iter(content) {
            if !urls.iter().any(|u| u == m.as_str()) {
                urls.push(m.as_str().to_string());
            }
        }
        let mut warnings = Vec::new();
        if urls.len() > MAX_PROMPT_ATTACHMENTS {
            warnings.push(format!("[Only the first {MAX_PROMPT_ATTACHMENTS} attachments were accepted.]"));
            urls.truncate(MAX_PROMPT_ATTACHMENTS);
        }
        let mut media = Vec::new();
        let mut remaining = MAX_DOWNLOAD_BYTES;
        for (i, raw) in urls.iter().enumerate() {
            if remaining == 0 {
                warnings.push("[Additional attachments were skipped: 40 MB total limit reached.]".into());
                break;
            }
            let url = raw.trim_end_matches(['.', ',', ';', ':', '!', '?']);
            let label = labels.get(raw.as_str()).or_else(|| labels.get(url)).cloned().unwrap_or_default();
            let saved = match self.client.download_file(org, url, remaining).await {
                Ok((bytes, ctype)) => {
                    remaining = remaining.saturating_sub(bytes.len());
                    let name = download_filename(url, &label, &ctype, i);
                    util::save_bytes(&self.ctx.media_dir(), &format!("{delivery}_{}_{name}", i + 1), &bytes)
                }
                Err(e) => Err(e.message),
            };
            match saved {
                Ok(p) => media.push(p),
                Err(e) => {
                    eprintln!("linear: attachment {url} failed: {e}");
                    let name = if label.is_empty() { download_filename(url, "", "", i) } else { label };
                    warnings.push(format!("[Attachment unavailable: {name}]"));
                }
            }
        }
        (media, warnings)
    }

    fn route(&self, target: &Target) -> Result<Value, SendError> {
        if target.meta_str("organization_id").is_some() {
            return Ok(target.meta.clone());
        }
        self.routes.lock().unwrap().get(&target.chat_id).cloned().ok_or_else(|| SendError::fatal("Linear outbound message has no agent session route"))
    }
}

#[async_trait]
impl Channel for Linear {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        if !self.store.has_installations(&self.cfg.client_id) {
            return Err("Connect at least one Linear workspace (Settings → Sign in) before enabling the channel.".into());
        }
        self.store.recover_processing();
        let listener = webhook::bind_again(&self.cfg.host, self.cfg.port).await?;
        let me = self.clone();
        let mut s2 = stop.clone();
        let server = tokio::spawn(webhook::serve(listener, MAX_WEBHOOK_BYTES, move |req| me.clone().handle(req), async move { s2.wait().await }));
        self.ctx.set_connected(Some(format!("webhook {}", self.cfg.webhook_url())));
        loop {
            let events = self.store.claim_webhooks(20);
            if events.is_empty() {
                tokio::select! {
                    _ = self.notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = stop.wait() => break,
                }
                continue;
            }
            for ev in events {
                if stop.is_set() {
                    break;
                }
                self.process_queued(ev).await;
            }
            if stop.is_set() {
                break;
            }
        }
        let _ = server.await;
        Ok(())
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let route = self.route(&msg.target)?;
        match msg.kind {
            OutKind::Progress => {
                return self.activity(&route, json!({ "type": "thought", "body": msg.text }), true).await.map_err(to_send_error);
            }
            OutKind::ToolHint => {
                for line in msg.text.lines().filter(|l| !l.trim().is_empty()) {
                    self.activity(&route, tool_hint_content(line), false).await.map_err(to_send_error)?;
                }
                return Ok(());
            }
            _ => {}
        }
        let mut parts = vec![msg.text.trim().to_string()];
        let org = route.get("organization_id").and_then(Value::as_str).unwrap_or("");
        let mut left_out = Vec::new();
        for p in &msg.media {
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match self.client.upload_file(org, p).await {
                Ok(url) => parts.push(format!("{}[{}]({})", if util::is_image(p) { "!" } else { "" }, markdown_label(&name), markdown_target(&url))),
                Err(e) => left_out.push((p.as_path(), e.message)),
            }
        }
        // What is said once the rest is there.
        let missing = |went: bool| if left_out.is_empty() { Ok(()) } else { Err(SendError::without_files(&left_out, went)) };
        let body = parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
        let options: Vec<Value> = msg.buttons.iter().flatten().map(|l| l.trim()).filter(|l| !l.is_empty()).map(|l| json!({ "label": l, "value": l })).collect();
        let (org, session) = (org.to_string(), route.get("agent_session_id").and_then(Value::as_str).unwrap_or("").to_string());
        if !options.is_empty() {
            let body = if body.is_empty() { "Choose an option.".to_string() } else { body };
            self.client
                .create_activity(&org, &session, json!({ "type": "elicitation", "body": body }), false, Some("select"), Some(json!({ "options": options })))
                .await
                .map_err(to_send_error)?;
            return missing(true);
        }
        if body.is_empty() {
            return missing(false);
        }
        self.activity(&route, json!({ "type": "response", "body": body }), false).await.map_err(to_send_error)?;
        missing(true)
    }
}

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "linear"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Cfg::from_ctx(&ctx)?;
        cfg.validate_runtime()?;
        Ok(Arc::new(Linear::new(ctx, cfg, Store::new(Store::default_path()))))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Cfg::from_ctx(ctx)?;
        cfg.validate_runtime()?;
        let names: Vec<String> = Store::new(Store::default_path())
            .list_installations(&cfg.client_id)
            .into_iter()
            .map(|i| if i.organization_name.is_empty() { i.organization_id } else { i.organization_name })
            .collect();
        let ws = if names.is_empty() { "no workspace connected yet (use Sign in)".to_string() } else { format!("workspaces: {}", names.join(", ")) };
        Ok(format!("Webhook: {}; OAuth callback: {}; {ws}", cfg.webhook_url(), cfg.redirect_uri()))
    }

    fn supports_login(&self) -> bool {
        true
    }

    /// OAuth install: open the authorize URL, take the callback (on a
    /// temporary listener, or the running channel's), exchange the code.
    async fn login(&self, ctx: &ChannelContext, login: Login) -> Result<Map<String, Value>, String> {
        let cfg = Cfg::from_ctx(ctx)?;
        cfg.validate_runtime()?;
        let (state, verifier) = oauth::create_flow();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let callback_path = cfg.callback_path.clone();
        // A sign-in begun before this one is cancelled by now, but holds the port
        // until it has noticed that.
        let until = tokio::time::Instant::now() + PORT_WAIT;
        let listener = loop {
            let e = match webhook::bind(&cfg.host, cfg.port).await {
                Ok(listener) => break Some(listener),
                Err(e) => e,
            };
            // The running channel listens on this port and handles the callback. (One
            // that is switched on but has failed listens to nobody.)
            let running = ctx.state.channels.get("linear").await;
            if running.is_some_and(|(_, c)| c.status().state == ChannelState::Running && c.int("port", 3979) == i64::from(cfg.port)) {
                break None;
            }
            if tokio::time::Instant::now() >= until || !login.sleep(Duration::from_millis(100)).await {
                oauth::remove(&state);
                return Err(format!("{e} (needed to receive the Linear authorization callback)"));
            }
        };
        if let Some(listener) = listener {
            let handler = move |req: Request| {
                let path = callback_path.clone();
                async move {
                    match (req.method.as_str(), req.path.as_str()) {
                        ("GET", p) if p == path => oauth::callback(&req),
                        ("GET", "/linear/health") => Response::json(200, &json!({ "ok": true })),
                        _ => Response::text(404, "not found"),
                    }
                }
            };
            tokio::spawn(webhook::serve(listener, 64 * 1024, handler, async move {
                let _ = stop_rx.await;
            }));
        }
        login.show(LoginStep::OpenUrl {
            url: oauth::authorization_url(&cfg, &state, &verifier),
            hint: format!("Authorize punibot in Linear. Linear sends the browser back to {}, which must reach this computer on port {}.", cfg.redirect_uri(), cfg.port),
        });
        let deadline = tokio::time::Instant::now() + oauth::FLOW_TTL;
        let result = loop {
            if let Some(r) = oauth::result(&state) {
                break Some(r);
            }
            if tokio::time::Instant::now() >= deadline || !login.sleep(Duration::from_millis(300)).await {
                break None;
            }
        };
        let _ = stop_tx.send(());
        oauth::remove(&state);
        let code = match result {
            None => return Err("Linear authorization expired or was cancelled.".into()),
            Some(Err(_)) => return Err("Linear authorization was cancelled.".into()),
            Some(Ok(code)) => code,
        };
        login.show(LoginStep::Working("Connecting the Linear workspace…".into()));
        let client = Client::new(ctx.http.clone(), cfg, Store::new(Store::default_path()));
        let inst = client.exchange_code(&code, &verifier).await.map_err(|e| format!("Linear authorization could not be completed: {e}"))?;
        let name = if inst.organization_name.is_empty() { inst.organization_id } else { inst.organization_name };
        login.show(LoginStep::Done(format!("Connected Linear workspace {name}.")));
        Ok(Map::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Cfg {
        Cfg {
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            webhook_secret: "webhook-secret".into(),
            public_base_url: "https://bot.example.com".into(),
            host: "127.0.0.1".into(),
            port: 3979,
            webhook_path: "/linear/webhook".into(),
            callback_path: "/linear/oauth/callback".into(),
            api_base: "https://api.linear.app".into(),
            authorize_url: oauth::AUTHORIZE_URL.into(),
        }
    }

    fn signed(body: &Value, secret: &str, delivery: &str) -> Request {
        let raw = body.to_string().into_bytes();
        let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes()), &raw);
        let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Request {
            method: "POST".into(),
            path: "/linear/webhook".into(),
            headers: vec![("linear-signature".into(), hex), ("linear-delivery".into(), delivery.into())],
            body: raw,
            ..Default::default()
        }
    }

    fn event(ts: f64) -> Value {
        json!({ "type": "AgentSessionEvent", "action": "created", "oauthClientId": "client-id", "organizationId": "org-1", "webhookTimestamp": (ts * 1000.0) as i64 })
    }

    #[test]
    fn webhook_signature_timestamp_and_app() {
        let t = now();
        let c = cfg();
        assert_eq!(verify_webhook(&c, &signed(&event(t), "webhook-secret", "d1"), t).unwrap().unwrap().0, "d1");
        assert_eq!(verify_webhook(&c, &signed(&event(t), "wrong", "d1"), t).unwrap_err().0, 401);
        let mut tampered = signed(&event(t), "webhook-secret", "d1");
        tampered.body.push(b' ');
        assert_eq!(verify_webhook(&c, &tampered, t).unwrap_err().0, 401);
        assert_eq!(verify_webhook(&c, &signed(&event(t - 120.0), "webhook-secret", "d1"), t).unwrap_err(), (401, "stale webhook"));
        assert_eq!(verify_webhook(&c, &signed(&event(t), "webhook-secret", ""), t).unwrap_err().0, 400);
        let mut other = event(t);
        other["oauthClientId"] = json!("other");
        assert_eq!(verify_webhook(&c, &signed(&other, "webhook-secret", "d2"), t).unwrap_err().0, 403);
        let mut comment = event(t);
        comment["type"] = json!("Comment");
        assert!(verify_webhook(&c, &signed(&comment, "webhook-secret", "d3"), t).unwrap().is_none());
        // Seconds and ISO timestamps are accepted too.
        assert!(webhook_timestamp(&json!(t)).is_some_and(|x| (x - t).abs() < 1.0));
        assert_eq!(webhook_timestamp(&json!("2026-01-01T00:00:00Z")), Some(1767225600.0));
    }

    #[test]
    fn public_base_url_rules() {
        assert_eq!(validate_public_base_url("https://bot.example.com/").unwrap(), "https://bot.example.com");
        assert!(validate_public_base_url("http://bot.example.com").is_err());
        assert!(validate_public_base_url("https://bot.example.com/path").is_err());
        assert!(validate_public_base_url("https://localhost").is_err());
        assert!(validate_public_base_url("https://192.168.1.2").is_err());
        assert!(validate_public_base_url("https://user:pw@bot.example.com").is_err());
    }

    #[test]
    fn authorize_url_uses_app_actor_pkce_and_scopes() {
        let url = oauth::authorization_url(&cfg(), "st", "verifier");
        assert!(url.starts_with("https://linear.app/oauth/authorize?client_id=client-id"));
        assert!(url.contains("actor=app") && url.contains("code_challenge_method=S256") && url.contains("state=st"));
        assert!(url.contains("scope=read%2Cwrite%2Capp%3Amentionable%2Capp%3Aassignable"));
        assert!(url.contains(&format!("redirect_uri={}", urlencoding::encode("https://bot.example.com/linear/oauth/callback"))));
    }

    #[test]
    fn oauth_callback_completes_only_registered_state() {
        let req = |q: &str| Request { method: "GET".into(), path: "/linear/oauth/callback".into(), query: q.into(), ..Default::default() };
        assert_eq!(oauth::callback(&req("state=unknown&code=c")).status, 400);
        let (state, _) = oauth::create_flow();
        assert_eq!(oauth::callback(&req(&format!("state={state}"))).status, 400);
        assert_eq!(oauth::callback(&req(&format!("state={state}&code=abc"))).status, 200);
        assert_eq!(oauth::result(&state), Some(Ok("abc".into())));
        assert_eq!(oauth::callback(&req(&format!("state={state}&code=again"))).status, 400, "only once");
        let (s2, _) = oauth::create_flow();
        let r = oauth::callback(&req(&format!("state={s2}&error=access_denied")));
        assert!(String::from_utf8_lossy(&r.body).contains("not completed"));
        assert!(matches!(oauth::result(&s2), Some(Err(_))));
    }

    #[test]
    fn prompt_and_issue_context() {
        let session = json!({ "id": "s1", "issueId": "issue-1", "comment": { "body": "from comment" } });
        let ctx = issue_context(&session);
        assert_eq!(ctx, "Current Linear issue:\n{\"id\": \"issue-1\"}");
        let payload = json!({ "promptContext": "please investigate" });
        assert_eq!(prompt_text(&payload, &session, &json!({}), "created", &ctx), "please investigate");
        assert_eq!(prompt_text(&json!({}), &session, &json!({}), "created", &ctx), format!("{ctx}\n\nfrom comment"));
        let act = json!({ "content": { "type": "prompt", "body": "continue" } });
        assert_eq!(prompt_text(&json!({}), &session, &act, "prompted", &ctx), format!("{ctx}\n\ncontinue"));
        assert_eq!(prompt_text(&json!({}), &session, &json!({ "body": "/help" }), "prompted", &ctx), "/help");
        let full = json!({ "issue": { "id": "i", "identifier": "CHE-6", "title": "Update docs" } });
        assert!(issue_context(&full).contains("\"identifier\": \"CHE-6\""));
        assert!(["/new", " /NEW ", "/reset now", "/new@puni\n\n[Attachment unavailable: a.png]"].into_iter().all(begins_anew));
        assert!(!["", "new", "/news", "/stop", "see /new"].into_iter().any(begins_anew));
    }

    #[test]
    fn tool_hints_redaction_and_names() {
        assert_eq!(display_tool_name("web_fetch"), "Web Fetch");
        assert_eq!(display_tool_name("mcp_api-call"), "MCP API Call");
        let c = tool_hint_content("exec(\"curl -H 'Authorization: Bearer abc123' x\")");
        assert_eq!(c["action"], "Exec");
        assert!(!c["parameter"].as_str().unwrap().contains("abc123"), "{c}");
        assert!(redact("password=hunter2 ok").contains("[redacted]"));
        assert!(redact("api_key: sk-123").contains("[redacted]"));
        assert_eq!(tool_hint_content("list_dir")["parameter"], "");
    }

    #[test]
    fn attachment_helpers() {
        let [md, bare, ..] = res();
        let text = "see ![shot.png](https://uploads.linear.app/a/b/c) and https://uploads.linear.app/x/y.pdf.";
        let caps: Vec<_> = md.captures_iter(text).map(|c| c[1].to_string()).collect();
        assert_eq!(caps, ["shot.png"]);
        assert_eq!(bare.find_iter(text).count(), 2);
        assert_eq!(download_filename("https://uploads.linear.app/a/b/c", "shot.png", "image/png", 0), "shot.png");
        assert_eq!(download_filename("https://uploads.linear.app/a/b/c", "", "image/png", 0), "c.png");
        assert_eq!(markdown_target("https://x/a b(1)"), "https://x/a%20b%281%29");
        assert_eq!(markdown_label("a[1]"), "a\\[1\\]");
    }
}
