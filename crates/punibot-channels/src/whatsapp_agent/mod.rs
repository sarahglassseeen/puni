//! WhatsApp Agent Platform: a personal agent talking to its creator through
//! the official Agent Platform REST API (`https://api.whatsapp.com/agent/v1`),
//! ported from nanobot's `whatsapp_agent` channel.
//!
//! This is not the `whatsapp` (linked device) channel:
//! - authentication is an opaque per-agent API token, not a device session;
//! - updates arrive by long-polling `GET /updates` with a server cursor;
//! - the agent can only talk to its creator, never in groups.
//!
//! The API allows one poll at a time and a small per-method budget (12–15
//! requests per minute), so everything is serial and paced; progress text
//! and tool hints are off unless `sendProgress` / `sendToolHints` are set.
//! The cursor, handled message ids and the creator id live in
//! `<data>/whatsapp-agent/state.json` (or `stateDir`), written before a
//! message is acknowledged so a crash never answers a message twice.
//!
//! Config (`channels.whatsapp_agent`): `token`, `allowFrom` (`user:…` ids;
//! pairing works too), `stateDir`, `pollTimeout` (0–25 s), `markRead`,
//! `typingIndicator`, `downloadMedia`, `deleteMediaAfterDownload`,
//! `maxMediaMb` (1–16), `retryAmbiguousSends`, `sendProgress`,
//! `sendToolHints`, `useProxy`, and the hidden `apiBase`.

pub mod protocol;
pub mod state;

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop, Target};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use protocol::{ApiError, InboundMessage, Kind, PollBatch};
use state::AgentState;

/// Requests kept below each per-method cap.
const RATE_MARGIN: usize = 1;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// 15 polls a minute is one every 4 s even with continuous traffic.
const MIN_POLL_GAP: Duration = Duration::from_millis(4100);
const POLL_LIMIT: u32 = 50;
/// The typing indicator expires after 25 s.
const TYPING_REFRESH: Duration = Duration::from_secs(20);
/// Stop refreshing the typing indicator after this many refreshes.
const TYPING_MAX_REFRESHES: u32 = 30;
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const POLL_REPLACED_SLEEP: Duration = Duration::from_secs(10);
/// After a non-retryable 4xx the poll will not succeed unchanged.
const BAD_REQUEST_SLEEP: Duration = Duration::from_secs(60);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
/// Retry progress of a partly delivered message is kept this long.
const PENDING_TTL: Duration = Duration::from_secs(180);

/// Local chat id: the platform has exactly one counterparty, the creator.
pub const CREATOR_CHAT_ID: &str = "creator";

pub const AUTH_FAILURE_MESSAGE: &str = "WhatsApp Agent API token was rejected. Regenerate it in WhatsApp → Settings → Agents → \
the agent's chat → Chat info → API key, then update the token in Settings → Channels.";

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "whatsapp_agent"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        let http = build_client(&ctx, &cfg)?;
        let st = AgentState::load(&cfg.state_path);
        Ok(Arc::new(WaAgent {
            ctx,
            cfg,
            http,
            limiter: Limiter::default(),
            state: Mutex::new(st),
            typing: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
        }))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        let http = build_client(ctx, &cfg)?;
        // timeout=0 answers at once instead of holding the poll slot.
        let resp = http
            .get(format!("{}/updates", cfg.base))
            .query(&[("limit", "1"), ("timeout", "0")])
            .bearer_auth(&cfg.token)
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("Could not reach the WhatsApp Agent API: {e}"))?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let err = protocol::classify_error(status, &body, false);
        match status {
            _ if status == 401 || err.code == 190 => {
                Err("The Authorization header was rejected. Re-copy the API key from the agent's chat.".into())
            }
            400 if err.code == protocol::CODE_INVALID_TOKEN => {
                Err("WhatsApp rejected this token. Regenerate it from the agent's chat info.".into())
            }
            200 | 204 => Ok("WhatsApp agent (token accepted)".into()),
            409 => Ok("WhatsApp agent (token accepted; a poller is already active for this agent: run one punibot per agent)".into()),
            _ => Err(format!("WhatsApp returned HTTP {status} while checking the token ({err}).")),
        }
    }
}

// ---------------------------------------------------------------------------
// Settings

#[derive(Debug, Clone)]
struct Settings {
    token: String,
    base: String,
    poll_timeout: u64,
    mark_read: bool,
    typing: bool,
    download_media: bool,
    delete_after_download: bool,
    max_media_bytes: u64,
    retry_ambiguous: bool,
    send_progress: bool,
    send_tool_hints: bool,
    state_path: PathBuf,
    /// The API is on this machine (tests): media URLs may be loopback too.
    allow_loopback: bool,
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default()
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let token = ctx.str("token");
        if token.is_empty() {
            return Err("WhatsApp Agent Platform needs a token: create an agent in WhatsApp → Settings → Agents, then copy its API key.".into());
        }
        let base = ctx.str_or("apiBase", protocol::API_BASE).trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base).map_err(|e| format!("Invalid apiBase: {e}"))?;
        let allow_loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1"));
        let dir = ctx.str("stateDir");
        let state_dir = match dir.strip_prefix('~') {
            _ if dir.is_empty() => state::default_state_dir(),
            Some(rest) => home().join(rest.trim_start_matches(['/', '\\'])),
            None => PathBuf::from(&dir),
        };
        Ok(Self {
            token,
            base,
            poll_timeout: ctx.int("pollTimeout", 25).clamp(0, 25) as u64,
            mark_read: ctx.bool("markRead", true),
            typing: ctx.bool("typingIndicator", true),
            download_media: ctx.bool("downloadMedia", true),
            delete_after_download: ctx.bool("deleteMediaAfterDownload", false),
            max_media_bytes: ctx.int("maxMediaMb", 16).clamp(1, 16) as u64 * 1024 * 1024,
            retry_ambiguous: ctx.bool("retryAmbiguousSends", false),
            // Each progress line spends the 12 sends/minute budget: opt-in.
            send_progress: ctx.bool("sendProgress", false),
            send_tool_hints: ctx.bool("sendToolHints", false),
            state_path: state_dir.join("state.json"),
            allow_loopback,
        })
    }
}

/// No redirects (media URLs are checked before they are fetched); the read
/// timeout stays well above the long-poll window.
fn build_client(ctx: &ChannelContext, cfg: &Settings) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs((cfg.poll_timeout + 15).max(40)))
        .user_agent(protocol::USER_AGENT);
    if let Some(p) = ctx.proxy_url().filter(|p| !p.trim().is_empty()) {
        b = b.proxy(reqwest::Proxy::all(&p).map_err(|e| format!("Invalid proxy URL: {e}"))?);
    }
    b.build().map_err(|e| format!("HTTP client error: {e}"))
}

// ---------------------------------------------------------------------------
// Rate limiting

/// Paces each API method over a rolling 60 s window (the API counts them
/// separately, so sends cannot borrow from the poll budget).
#[derive(Default)]
struct Limiter {
    events: tokio::sync::Mutex<HashMap<&'static str, VecDeque<Instant>>>,
}

fn method_limit(method: &str) -> usize {
    let cap = protocol::RATE_LIMITS.iter().find(|(m, _)| *m == method).map(|(_, l)| *l).unwrap_or(1);
    cap.saturating_sub(RATE_MARGIN).max(1)
}

impl Limiter {
    async fn acquire(&self, method: &'static str) {
        let limit = method_limit(method);
        loop {
            let wait = {
                let mut all = self.events.lock().await;
                let ev = all.entry(method).or_default();
                let now = Instant::now();
                while ev.front().is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW) {
                    ev.pop_front();
                }
                if ev.len() < limit {
                    ev.push_back(now);
                    return;
                }
                let oldest = ev.front().copied().unwrap_or(now);
                RATE_WINDOW.saturating_sub(now.duration_since(oldest)) + Duration::from_millis(50)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Errors

#[derive(Debug)]
enum WaError {
    /// The token was rejected: retrying cannot help.
    Auth(String),
    Api(ApiError),
    /// `connect`: the request never reached the API (safe to resend).
    Transport { message: String, connect: bool },
    /// The state file cannot be written.
    State(String),
    /// This file cannot go, however often it is tried.
    File(String),
}

impl std::fmt::Display for WaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaError::Auth(m) | WaError::State(m) | WaError::File(m) => f.write_str(m),
            WaError::Api(e) => write!(f, "{e}"),
            WaError::Transport { message, .. } => f.write_str(message),
        }
    }
}

impl From<reqwest::Error> for WaError {
    fn from(e: reqwest::Error) -> Self {
        WaError::Transport { message: e.to_string(), connect: e.is_connect() }
    }
}

impl WaError {
    /// A send failure as the manager sees it: only provable non-delivery is
    /// retried, unless `retryAmbiguousSends` accepts possible duplicates.
    fn into_send_error(self, retry_ambiguous: bool) -> SendError {
        match self {
            WaError::Auth(m) => SendError::fatal(format!("{AUTH_FAILURE_MESSAGE} ({m})")),
            WaError::State(m) | WaError::File(m) => SendError::fatal(m),
            WaError::Api(e) => {
                let retryable = e.retryable() || (e.ambiguous() && retry_ambiguous);
                SendError {
                    message: format!("WhatsApp Agent API: {e}"),
                    retryable,
                    retry_after: e.rate_limited().then_some(Duration::from_secs(15)),
                }
            }
            WaError::Transport { message, connect } => {
                SendError { message, retryable: connect || retry_ambiguous, retry_after: None }
            }
        }
    }
}

enum Body {
    Empty,
    Json(Value),
    Form(reqwest::multipart::Form),
}

// ---------------------------------------------------------------------------
// Driver

struct WaAgent {
    ctx: ChannelContext,
    cfg: Settings,
    http: reqwest::Client,
    limiter: Limiter,
    state: Mutex<AgentState>,
    typing: Mutex<Option<JoinHandle<()>>>,
    /// Parts already accepted of a message the manager is retrying, so a
    /// retry does not resend them: content key → (next part, when, the files
    /// before it that could not go, and why).
    pending: Mutex<HashMap<u64, (usize, Instant, Vec<(PathBuf, String)>)>>,
}

impl WaAgent {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.base)
    }

    /// One API request: (status, JSON body or Null).
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        key: &'static str,
        query: &[(&str, String)],
        body: Body,
        timeout: Option<Duration>,
    ) -> Result<(u16, Value), WaError> {
        self.limiter.acquire(key).await;
        let mut req = self.http.request(method, self.url(path)).bearer_auth(&self.cfg.token);
        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        req = match body {
            Body::Empty => req,
            Body::Json(v) => req.json(&v),
            Body::Form(f) => req.multipart(f),
        };
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        if status == 204 {
            return Ok((204, Value::Null));
        }
        let bytes = resp.bytes().await?;
        Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    /// Like [`Self::request`], but non-2xx becomes a classified error.
    async fn request_ok(&self, method: reqwest::Method, path: &str, key: &'static str, body: Body) -> Result<Value, WaError> {
        let timeout = (key == "media").then_some(MEDIA_TIMEOUT);
        let (status, payload) = self.request(method, path, key, &[], body, timeout).await?;
        if (200..300).contains(&status) {
            return Ok(payload);
        }
        let err = protocol::classify_error(status, &payload, key == "media");
        if err.invalid_token() {
            return Err(WaError::Auth(err.to_string()));
        }
        Err(WaError::Api(err))
    }

    fn persist(&self) -> Result<(), String> {
        let snapshot = self.state.lock().unwrap().clone();
        snapshot.save(&self.cfg.state_path)
    }

    // ----- polling

    async fn poll_once(&self, timeout: u64) -> Result<Option<PollBatch>, WaError> {
        let offset = {
            let mut st = self.state.lock().unwrap();
            match st.offset {
                Some(o) => o,
                None => {
                    // An offset-less 204 carries no cursor, so start at the
                    // retained cursor 0 and skip history older than now.
                    st.offset = Some(0);
                    st.ignore_before = Some(chrono::Utc::now().timestamp());
                    drop(st);
                    self.persist().map_err(WaError::State)?;
                    0
                }
            }
        };
        let query = [("limit", POLL_LIMIT.to_string()), ("timeout", timeout.to_string()), ("offset", offset.to_string())];
        let (status, payload) = self.request(reqwest::Method::GET, "/updates", "updates", &query, Body::Empty, None).await?;
        match status {
            // No body and no cursor: the next poll reuses the same offset.
            204 => Ok(None),
            200 => Ok(Some(protocol::parse_poll_batch(&payload))),
            _ => {
                let err = protocol::classify_error(status, &payload, false);
                if err.invalid_token() {
                    return Err(WaError::Auth(err.to_string()));
                }
                Err(WaError::Api(err))
            }
        }
    }

    async fn process_batch(self: &Arc<Self>, batch: PollBatch) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap();
            for r in &batch.statuses {
                st.note_status(&r.wamid, &r.status);
            }
        }
        for msg in &batch.messages {
            {
                let mut st = self.state.lock().unwrap();
                if let Some(before) = st.ignore_before {
                    // Never answer retained history or undated entries.
                    if msg.timestamp.is_none_or(|t| t < before) {
                        continue;
                    }
                }
                if st.has_message(&msg.wamid) {
                    continue;
                }
                // Recorded before handling: a crash re-reads the batch but
                // never answers the same message twice.
                st.note_message(&msg.wamid);
            }
            self.persist()?;
            self.dispatch(msg, batch.names.get(&msg.sender).cloned()).await;
        }
        if let Some(next) = batch.next_offset {
            self.state.lock().unwrap().accept_offset(next);
        }
        self.persist()
    }

    fn sender_allowed(&self, sender: &str) -> bool {
        self.ctx.is_allowed(sender) || sender.strip_prefix("user:").is_some_and(|bare| self.ctx.is_allowed(bare))
    }

    async fn dispatch(self: &Arc<Self>, msg: &InboundMessage, name: Option<String>) {
        if msg.kind == Kind::Reaction || !msg.is_user_authored() {
            // Reactions carry no reply; agent-authored entries are echoes.
            return;
        }
        if msg.kind == Kind::Unknown {
            eprintln!("whatsapp_agent: ignoring an unsupported message type");
            return;
        }
        // The freshest inbound id is the only value the API accepts in `to`.
        self.state.lock().unwrap().note_creator(&msg.sender);
        let allowed = self.sender_allowed(&msg.sender);
        let (media, text) = if allowed {
            if self.cfg.mark_read || self.cfg.typing {
                self.acknowledge(&msg.wamid).await;
            }
            self.materialize(msg).await
        } else {
            // Unknown sender: no receipt, no download; core sends the
            // pairing code.
            (Vec::new(), msg.text.clone())
        };
        let inbound = Inbound {
            sender_id: msg.sender.clone(),
            sender_name: name,
            chat_id: CREATOR_CHAT_ID.into(),
            text,
            media,
            is_dm: true,
            meta: json!({ "message_id": msg.wamid, "wa_id": msg.sender }),
            authorized: Some(allowed),
            // `allowFrom` may name him without the `user:`; the core asks for
            // that entry when he uses /pairing.
            authorization_id: msg.sender.strip_prefix("user:").map(str::to_string),
            ..Default::default()
        };
        self.ctx.receive(self.clone(), inbound).await;
    }

    /// Mark read (required for the typing indicator) and show typing. A
    /// receipt is an affordance, never a gate.
    async fn acknowledge(self: &Arc<Self>, wamid: &str) {
        match self.request_ok(reqwest::Method::POST, "/statuses", "statuses", Body::Json(self.status_body(wamid))).await {
            Ok(_) if self.cfg.typing => self.start_typing(wamid),
            Ok(_) => {}
            Err(e) => eprintln!("whatsapp_agent: read/typing receipt failed: {e}"),
        }
    }

    fn status_body(&self, wamid: &str) -> Value {
        let mut body = json!({ "messaging_product": "whatsapp", "status": "read", "message_id": wamid });
        if self.cfg.typing {
            // `type` is required and only accepts "text".
            body["typing_indicator"] = json!({ "type": "text" });
        }
        body
    }

    fn start_typing(self: &Arc<Self>, wamid: &str) {
        let me = Arc::downgrade(self);
        let wamid = wamid.to_string();
        let task = tokio::spawn(async move {
            for _ in 0..TYPING_MAX_REFRESHES {
                tokio::time::sleep(TYPING_REFRESH).await;
                let Some(me) = me.upgrade() else { return };
                let body = Body::Json(me.status_body(&wamid));
                if let Err(e) = me.request_ok(reqwest::Method::POST, "/statuses", "statuses", body).await {
                    eprintln!("whatsapp_agent: typing refresh stopped: {e}");
                    return;
                }
            }
        });
        if let Some(old) = self.typing.lock().unwrap().replace(task) {
            old.abort();
        }
    }

    fn stop_typing(&self) {
        if let Some(t) = self.typing.lock().unwrap().take() {
            t.abort();
        }
    }

    // ----- inbound media

    /// Attachments and text for the agent.
    async fn materialize(&self, msg: &InboundMessage) -> (Vec<PathBuf>, String) {
        let caption = if msg.text.is_empty() { msg.media.as_ref().map(|m| m.caption.clone()).unwrap_or_default() } else { msg.text.clone() };
        let Some(media) = msg.media.as_ref() else {
            let text = if caption.is_empty() && msg.kind.is_media() { msg.kind.placeholder().to_string() } else { caption };
            return (Vec::new(), text);
        };
        let path = if self.cfg.download_media {
            match self.download_media(msg).await {
                Ok(p) => Some(p),
                Err(e) => {
                    eprintln!("whatsapp_agent: media {} not downloaded: {e}", media.media_id);
                    None
                }
            }
        } else {
            None
        };
        let Some(path) = path else {
            return (Vec::new(), if caption.is_empty() { msg.kind.placeholder().to_string() } else { caption });
        };
        if msg.kind == Kind::Audio && media.voice {
            // Core transcribes audio; the caption (usually empty) stays.
            return (vec![path], caption);
        }
        let text = if !caption.is_empty() {
            caption
        } else if !media.filename.is_empty() {
            format!("{} {}", msg.kind.placeholder(), media.filename)
        } else {
            msg.kind.placeholder().to_string()
        };
        (vec![path], text)
    }

    async fn download_media(&self, msg: &InboundMessage) -> Result<PathBuf, String> {
        let media = msg.media.as_ref().ok_or("no media")?;
        let limit = protocol::media_limit_for(msg.kind).min(self.cfg.max_media_bytes);
        let id = urlencoding::encode(&media.media_id).into_owned();
        let meta = self.request_ok(reqwest::Method::GET, &format!("/media/{id}"), "media", Body::Empty).await.map_err(|e| e.to_string())?;
        let url = meta.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if url.is_empty() {
            return Err("the media metadata has no URL".into());
        }
        // The URL comes from the API but is still an untrusted target.
        punibot_core::tools::web::resolve_url_target(&url, self.cfg.allow_loopback, &[])
            .await
            .map_err(|e| format!("refusing unsafe media URL: {e}"))?;
        let data = self.fetch_media(&url, limit).await?;
        if !protocol::digest_matches(&media.sha256, &data) {
            return Err("sha256 mismatch".into());
        }
        if let Some(hex) = meta.get("sha256").and_then(Value::as_str) {
            if !protocol::digest_matches(hex, &data) {
                return Err("sha256 mismatch".into());
            }
        }
        let path = self.media_target(msg);
        std::fs::write(&path, &data).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
        if self.cfg.delete_after_download {
            if let Err(e) = self.request_ok(reqwest::Method::DELETE, &format!("/media/{id}"), "media", Body::Empty).await {
                eprintln!("whatsapp_agent: could not delete media {}: {e}", media.media_id);
            }
        }
        Ok(path)
    }

    async fn fetch_media(&self, url: &str, limit: u64) -> Result<Vec<u8>, String> {
        self.limiter.acquire("media").await;
        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.cfg.token)
            .timeout(MEDIA_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("download failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("download failed: HTTP {}", resp.status().as_u16()));
        }
        if resp.content_length().is_some_and(|n| n > limit) {
            return Err(format!("the media is larger than {limit} bytes"));
        }
        let mut stream = resp.bytes_stream();
        let mut data = Vec::new();
        while let Some(chunk) = stream.next().await {
            data.extend_from_slice(&chunk.map_err(|e| format!("download failed: {e}"))?);
            if data.len() as u64 > limit {
                return Err(format!("the media is larger than {limit} bytes"));
            }
        }
        Ok(data)
    }

    /// `<media>/whatsapp_agent/<name>-<hash of wamid><ext>`.
    fn media_target(&self, msg: &InboundMessage) -> PathBuf {
        let media = msg.media.as_ref();
        let filename = media.map(|m| m.filename.as_str()).unwrap_or("");
        let fp = Path::new(filename);
        let ext = fp
            .extension()
            .map(|e| format!(".{}", sanitize(&e.to_string_lossy(), 10)))
            .filter(|e| e.len() > 1)
            .unwrap_or_else(|| protocol::extension_for_mime(media.map(|m| m.mime_type.as_str()).unwrap_or("")).to_string());
        let stem = fp.file_stem().map(|s| sanitize(&s.to_string_lossy(), 60)).filter(|s| !s.is_empty()).unwrap_or_else(|| sanitize(&msg.wamid, 60));
        let stem = if stem.is_empty() { "media".to_string() } else { stem };
        let digest = &protocol::sha256_hex(msg.wamid.as_bytes())[..12];
        self.ctx.media_dir().join(format!("{stem}-{digest}{ext}"))
    }

    // ----- outbound

    /// Where replies go: the sender of the message being answered, else the
    /// last known creator id.
    fn recipient(&self, target: &Target) -> String {
        if let Some(id) = target.meta_str("wa_id") {
            return id.to_string();
        }
        if target.chat_id.contains(':') {
            return target.chat_id.clone();
        }
        self.state.lock().unwrap().creator_id.clone()
    }

    fn remember_sent(&self, response: &Value) {
        if let Some(id) = response.pointer("/messages/0/id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.state.lock().unwrap().note_status(id, "sent");
        }
    }

    async fn send_text(&self, to: &str, body: &str, reply_to: Option<&str>) -> Result<(), WaError> {
        let mut payload = json!({ "messaging_product": "whatsapp", "to": to, "type": "text", "text": { "body": body } });
        if let Some(id) = reply_to {
            payload["context"] = json!({ "message_id": id });
        }
        let resp = self.request_ok(reqwest::Method::POST, "/messages", "messages", Body::Json(payload)).await?;
        self.remember_sent(&resp);
        Ok(())
    }

    async fn send_media(&self, to: &str, path: &Path) -> Result<(), WaError> {
        let meta = std::fs::metadata(path).map_err(|e| WaError::File(format!("cannot be read: {e}")))?;
        if !meta.is_file() {
            return Err(WaError::File("it is not a file".into()));
        }
        let mut mime = protocol::mime_for_path(path);
        if !protocol::ACCEPTED_UPLOAD_MIME.contains(&mime.as_str()) {
            // Formats outside the platform's list can only be documents.
            mime = "application/octet-stream".into();
        }
        let kind = protocol::outbound_kind_for_mime(&mime);
        let most = protocol::media_limit_for(kind);
        let place = match kind {
            _ if self.cfg.max_media_bytes < most => "the setting of this channel",
            Kind::Sticker => "WhatsApp (where a .webp picture counts as a sticker)",
            Kind::Image => "WhatsApp (for a picture)",
            _ => "WhatsApp",
        };
        let limit = most.min(self.cfg.max_media_bytes);
        if meta.len() > limit {
            return Err(WaError::File(too_large(limit, place)));
        }
        let data = std::fs::read(path).map_err(|e| WaError::Transport { message: format!("cannot read {}: {e}", path.display()), connect: true })?;
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let part = reqwest::multipart::Part::bytes(data)
            .file_name(name.clone())
            .mime_str(&mime)
            .map_err(|e| WaError::Transport { message: e.to_string(), connect: true })?;
        let form = reqwest::multipart::Form::new().text("messaging_product", "whatsapp").text("type", mime.clone()).part("file", part);
        let up = self.request_ok(reqwest::Method::POST, "/media", "media", Body::Form(form)).await?;
        let media_id = up.get("id").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).filter(|s| !s.is_empty() && s != "null");
        let Some(media_id) = media_id else {
            return Err(WaError::Api(ApiError {
                status: 0,
                code: 0,
                message: "media upload returned no id".into(),
                details: String::new(),
                fbtrace_id: String::new(),
                media_endpoint: true,
            }));
        };
        // Only the object matching `type`: the others would be validated too.
        let object = if kind == Kind::Document { json!({ "id": media_id, "filename": name }) } else { json!({ "id": media_id }) };
        let mut payload = json!({ "messaging_product": "whatsapp", "to": to, "type": kind.as_str() });
        payload[kind.as_str()] = object;
        let resp = self.request_ok(reqwest::Method::POST, "/messages", "messages", Body::Json(payload)).await?;
        self.remember_sent(&resp);
        Ok(())
    }

    async fn send_part(&self, to: &str, part: &Part<'_>) -> Result<(), WaError> {
        match part {
            Part::Text(t, quote) => self.send_text(to, t, *quote).await,
            Part::File(p) => self.send_media(to, p).await,
        }
    }
}

enum Part<'a> {
    Text(String, Option<&'a str>),
    File(&'a Path),
}

fn sanitize(s: &str, max: usize) -> String {
    let clean: String = s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' }).take(max).collect();
    clean.trim_matches('_').to_string()
}

/// Buttons as text rows (the API has no buttons for agents).
fn with_buttons(text: &str, buttons: &[Vec<String>]) -> String {
    let rows: Vec<String> = buttons
        .iter()
        .map(|r| r.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" "))
        .filter(|r| !r.is_empty())
        .collect();
    if rows.is_empty() {
        return text.to_string();
    }
    format!("{}\n\n{}", text.trim_end(), rows.join("\n")).trim().to_string()
}

fn content_key(msg: &Outbound, text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    msg.target.chat_id.hash(&mut h);
    text.hash(&mut h);
    msg.media.hash(&mut h);
    (msg.kind as u8).hash(&mut h);
    h.finish()
}

#[async_trait]
impl Channel for WaAgent {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let reset = self.state.lock().unwrap().reset_for_token(&self.cfg.token);
        if reset {
            eprintln!("whatsapp_agent: new token; starting a fresh poll cursor");
        }
        let mut backoff = Duration::from_secs(1);
        let mut last_poll: Option<Instant> = None;
        let mut connected = false;
        let result = loop {
            if stop.is_set() {
                break Ok(());
            }
            if let Some(gap) = last_poll.map(|l| l.elapsed()).filter(|g| *g < MIN_POLL_GAP) {
                if !stop.sleep(MIN_POLL_GAP - gap).await {
                    break Ok(());
                }
            }
            last_poll = Some(Instant::now());
            // The first poll after (re)connecting returns at once, so the
            // channel shows as running without waiting a long-poll window.
            let timeout = if connected { self.cfg.poll_timeout } else { 0 };
            let polled = tokio::select! {
                r = self.poll_once(timeout) => r,
                _ = stop.wait() => break Ok(()),
            };
            let wait = match polled {
                Ok(batch) => {
                    if !connected {
                        connected = true;
                        self.ctx.set_connected(Some("WhatsApp agent".into()));
                    }
                    backoff = Duration::from_secs(1);
                    if let Some(batch) = batch {
                        if let Err(e) = self.process_batch(batch).await {
                            // Going on would acknowledge traffic against
                            // state that cannot survive a restart.
                            break Err(e);
                        }
                    }
                    continue;
                }
                Err(WaError::Auth(m)) => break Err(format!("{AUTH_FAILURE_MESSAGE} ({m})")),
                Err(WaError::State(m) | WaError::File(m)) => break Err(m),
                Err(WaError::Api(e)) if e.poll_replaced() => {
                    self.ctx.set_reconnecting(&format!("Another poller took over this agent (run one punibot per agent token): {e}"));
                    POLL_REPLACED_SLEEP
                }
                Err(WaError::Api(e)) if e.rate_limited() || e.status >= 500 => {
                    self.ctx.set_reconnecting(&format!("WhatsApp Agent poll failed: {e}"));
                    let w = backoff;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                    w
                }
                Err(WaError::Api(e)) => {
                    self.ctx.set_reconnecting(&format!("WhatsApp Agent poll rejected: {e}"));
                    BAD_REQUEST_SLEEP
                }
                Err(WaError::Transport { message, .. }) => {
                    self.ctx.set_reconnecting(&format!("WhatsApp Agent poll failed: {message}"));
                    let w = backoff;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                    w
                }
            };
            connected = false;
            if !stop.sleep(wait).await {
                break Ok(());
            }
        };
        self.stop_typing();
        if let Err(e) = self.persist() {
            eprintln!("whatsapp_agent: {e}");
        }
        result
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        match msg.kind {
            OutKind::Progress if !self.cfg.send_progress => return Ok(()),
            OutKind::ToolHint if !self.cfg.send_tool_hints => return Ok(()),
            _ => {}
        }
        let to = self.recipient(&msg.target);
        if to.is_empty() {
            return Err(SendError::fatal("No creator identifier is known yet; wait for a message from the creator."));
        }
        if matches!(msg.kind, OutKind::Answer | OutKind::Command | OutKind::Pairing) {
            // A reply clears the typing indicator.
            self.stop_typing();
        }
        let quote = (!msg.proactive && matches!(msg.kind, OutKind::Answer | OutKind::Command | OutKind::Pairing))
            .then(|| msg.target.meta_str("message_id"))
            .flatten();
        let text = with_buttons(&msg.text, &msg.buttons);
        let mut parts: Vec<Part> = Vec::new();
        for chunk in split_message(&text, protocol::TEXT_MAX_CHARS, false) {
            if !chunk.trim().is_empty() {
                parts.push(Part::Text(chunk, if parts.is_empty() { quote } else { None }));
            }
        }
        parts.extend(msg.media.iter().map(|p| Part::File(p.as_path())));

        let key = content_key(msg, &text);
        let (start, mut left_out) = {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|_, (_, at, _)| at.elapsed() < PENDING_TTL);
            pending.get(&key).map(|(n, _, files)| (*n, files.clone())).unwrap_or_default()
        };
        for (i, part) in parts.iter().enumerate().skip(start) {
            if let Err(e) = self.send_part(&to, part).await {
                let err = e.into_send_error(self.cfg.retry_ambiguous);
                // The words are there already, and other files still can go.
                if let (Part::File(p), false) = (part, err.retryable) {
                    left_out.push((p.to_path_buf(), err.message));
                    continue;
                }
                let mut pending = self.pending.lock().unwrap();
                if err.retryable {
                    pending.insert(key, (i, Instant::now(), left_out));
                } else {
                    pending.remove(&key);
                }
                return Err(err);
            }
        }
        self.pending.lock().unwrap().remove(&key);
        if left_out.is_empty() {
            return Ok(());
        }
        let files: Vec<(&Path, String)> = left_out.iter().map(|(p, why)| (p.as_path(), why.clone())).collect();
        Err(SendError::without_files(&files, files.len() < parts.len()))
    }

    async fn turn_finished(&self, _target: &Target) {
        self.stop_typing();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_keep_a_margin() {
        assert_eq!(method_limit("messages"), 11);
        assert_eq!(method_limit("updates"), 14);
        assert_eq!(method_limit("other"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn limiter_paces_each_method_separately() {
        let l = Limiter::default();
        let t0 = tokio::time::Instant::now();
        for _ in 0..11 {
            l.acquire("messages").await;
        }
        l.acquire("statuses").await;
        assert!(t0.elapsed() < Duration::from_secs(1));
        // The 12th send waits for the window to roll over. `Instant` in the
        // limiter is std time, so only check that it does wait.
        let done = tokio::time::timeout(Duration::from_millis(10), l.acquire("messages")).await;
        assert!(done.is_err());
    }

    #[test]
    fn send_errors_retry_only_provable_non_delivery() {
        let api = |status, code| WaError::Api(ApiError { status, code, message: String::new(), details: String::new(), fbtrace_id: String::new(), media_endpoint: false });
        assert!(api(429, 130429).into_send_error(false).retryable);
        assert!(api(503, 131016).into_send_error(false).retryable);
        assert!(!api(500, 2).into_send_error(false).retryable);
        assert!(api(500, 2).into_send_error(true).retryable);
        assert!(!api(400, 131009).into_send_error(true).retryable);
        assert!(WaError::Transport { message: "x".into(), connect: true }.into_send_error(false).retryable);
        assert!(!WaError::Transport { message: "x".into(), connect: false }.into_send_error(false).retryable);
        assert!(!WaError::Auth("x".into()).into_send_error(true).retryable);
    }

    #[test]
    fn buttons_become_text_rows() {
        let b = vec![vec!["Yes".to_string(), "No".to_string()]];
        assert_eq!(with_buttons("Pick", &b), "Pick\n\n[Yes] [No]");
        assert_eq!(with_buttons("Pick", &[]), "Pick");
    }

    #[test]
    fn sanitize_keeps_names_safe() {
        assert_eq!(sanitize("..\\..\\evil name", 60), "evil_name");
        assert_eq!(sanitize("wamid.HBg=", 60), "wamid_HBg");
    }
}
