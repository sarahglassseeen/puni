//! QQ official bot: the bot gateway (WebSocket, Discord-like ops) brings
//! C2C, group @ and guild direct messages in; the OpenAPI v2 sends passive
//! replies (`msg_id` + `msg_seq`). Ported from nanobot's
//! `channels/qq/runtime.py` (which uses the `botpy` SDK; done by hand here)
//! and `connect.py` (QR app setup, as [`ChannelFactory::login`]).
//!
//! Chats: C2C and groups use the user / group openid as chat id (as
//! nanobot), guild DMs `dms:<guild_id>`, guild channels `channel:<id>` (only
//! with the guild intent in `intents`). QQ only delivers group messages that
//! @mention the bot.
//!
//! QQ takes only a few replies to one message (four in a private chat). They
//! are counted ([`Replies`]) and kept for the answer: what PUNI says on the way
//! to it goes out only while enough of them are left, and an answer that needs
//! more goes on as messages of our own, without `msg_id`. A long text that is
//! left out goes in front of the answer: it can be the better part of it.
//! What answers nobody (a job of the morning after) is a message of our own from
//! the start: QQ takes no reply to a message that is older than an hour.
//!
//! Hidden settings (for tests): `tokenUrl`, `apiBase`, `gatewayUrl`,
//! `portalBase`, `intents`.

use crate::ws;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::{gap, open_fence, split_message, with_quote};
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, Login, LoginStep, OutKind, Outbound, SendError, Stop, Target};
use punibot_core::say;
use reqwest::Method;
use serde_json::{json, Map, Value};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use crate::util;

const TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
const API_BASE: &str = "https://api.sgroup.qq.com";
const PORTAL_BASE: &str = "https://q.qq.com";
/// `public_messages` (C2C + group @) and `direct_message` (guild DMs), as nanobot.
const INTENTS: i64 = (1 << 25) | (1 << 12);
const MAX_TEXT: usize = 4000;
const QUOTE_MAX: usize = 4000;
const SEEN_MAX: usize = 1000;
/// From so many characters on, what the model writes beside a call can be its
/// whole answer (as in `thrift`).
const WHOLE_ANSWER: usize = 200;
/// How long the replies to a message are remembered. (Longer than QQ takes any:
/// a job of the next morning still knows that yesterday's message is too old.)
const REPLIES_KEPT: Duration = Duration::from_secs(24 * 3600);
const DEFAULT_ACK: &str = "⏳ Processing...";
const FILE_TYPE_IMAGE: u8 = 1;
const FILE_TYPE_FILE: u8 = 4;
const LOGIN_TTL: Duration = Duration::from_secs(600);
const LOGIN_POLL: Duration = Duration::from_secs(2);
/// The portal serves a JS challenge to requests that do not look like a browser.
const PORTAL_UA: &str = "Mozilla/5.0 (QQBot/1.0)";

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "qq"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(QQ::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let bot = QQ::new(ctx.clone(), Settings::from_ctx(ctx)?);
        if let Err(e) = bot.token().await {
            return Err(if e.retryable { format!("Could not reach QQ now, try again later ({e}).") } else { format!("QQ rejected the AppID / AppSecret ({e}).") });
        }
        match bot.api(Method::GET, "/users/@me", None).await {
            Ok(me) => Ok(format!("bot {}", me.get("username").and_then(Value::as_str).unwrap_or(&bot.cfg.app_id))),
            Err(_) => Ok(format!("app {}", bot.cfg.app_id)),
        }
    }

    fn supports_login(&self) -> bool {
        true
    }

    /// Scan the QQ Bot QR binding page; the portal returns the AppID and the
    /// secret encrypted (AES-256-GCM) with a key made here.
    async fn login(&self, ctx: &ChannelContext, login: Login) -> Result<Map<String, Value>, String> {
        let portal = ctx.str_or("portalBase", PORTAL_BASE).trim_end_matches('/').to_string();
        let mut key = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut key).map_err(|_| "no randomness".to_string())?;
        let b64 = base64::engine::general_purpose::STANDARD;
        let data = portal_post(ctx, &portal, "/lite/create_bind_task", json!({ "key": b64.encode(key) })).await.map_err(|e| format!("Unable to start QQ QR login: {e}"))?;
        let task_id = id_string(data.get("task_id"));
        if task_id.is_empty() {
            return Err("QQ did not return a QR task id".into());
        }
        let url = format!("{portal}/qqbot/openclaw/connect.html?task_id={}&_wv=2", urlencoding::encode(&task_id));
        login.show(LoginStep::Qr { data: url, hint: "Scan with mobile QQ to connect the bot.".into() });
        let deadline = Instant::now() + LOGIN_TTL;
        loop {
            if !login.sleep(LOGIN_POLL).await {
                return Err("cancelled".into());
            }
            if Instant::now() > deadline {
                return Err("This QQ QR code expired. Start again.".into());
            }
            // A portal error is not proof the scan failed: keep waiting.
            let Ok(result) = portal_post(ctx, &portal, "/lite/poll_bind_result", json!({ "task_id": task_id })).await else { continue };
            match result.get("status").and_then(Value::as_i64) {
                Some(3) => return Err("This QQ QR code expired. Start again.".into()),
                Some(2) => {}
                _ => continue,
            }
            let app_id = id_string(result.get("bot_appid"));
            let encrypted = result.get("bot_encrypt_secret").and_then(Value::as_str).unwrap_or("");
            let secret = decrypt_secret(encrypted, &key).map_err(|e| format!("QQ secret could not be decrypted: {e}"))?;
            if app_id.is_empty() || secret.is_empty() {
                return Err("QQ confirmed the scan but returned no credentials.".into());
            }
            login.show(LoginStep::Done("QQ is connected.".into()));
            let mut out = Map::new();
            out.insert("appId".into(), json!(app_id));
            out.insert("secret".into(), json!(secret));
            return Ok(out);
        }
    }
}

async fn portal_post(ctx: &ChannelContext, portal: &str, path: &str, body: Value) -> Result<Value, String> {
    let resp = ctx
        .http
        .post(format!("{portal}{path}"))
        .header("Accept", "application/json")
        .header("User-Agent", PORTAL_UA)
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.map_err(|e| format!("HTTP {status}: {e}"))?;
    if v.get("retcode").and_then(Value::as_i64) != Some(0) {
        return Err(v.get("msg").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("QQ portal error for {path}")));
    }
    Ok(v.get("data").filter(|d| d.is_object()).cloned().unwrap_or_else(|| json!({})))
}

/// `base64(nonce(12) | ciphertext | tag)` with AES-256-GCM.
fn decrypt_secret(encrypted: &str, key: &[u8]) -> Result<String, String> {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    let raw = base64::engine::general_purpose::STANDARD.decode(encrypted.trim()).map_err(|e| e.to_string())?;
    if raw.len() < 12 + 16 {
        return Err("too short".into());
    }
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).map_err(|_| "bad key".to_string())?);
    let nonce = Nonce::try_assume_unique_for_key(&raw[..12]).map_err(|_| "bad nonce".to_string())?;
    let mut buf = raw[12..].to_vec();
    let plain = key.open_in_place(nonce, Aad::empty(), &mut buf).map_err(|_| "authentication failed".to_string())?;
    String::from_utf8(plain.to_vec()).map_err(|e| e.to_string())
}

/// An id that may come as a string or a number.
fn id_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Settings and driver

#[derive(Debug, Clone)]
struct Settings {
    app_id: String,
    secret: String,
    token_url: String,
    api: String,
    gateway_url: String,
    intents: i64,
    markdown: bool,
    ack: String,
    media_dir: Option<PathBuf>,
    max_bytes: u64,
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let (app_id, secret) = (ctx.str("appId"), ctx.str("secret"));
        if app_id.is_empty() || secret.is_empty() {
            return Err("The QQ AppID and AppSecret are required (or sign in with the QR code).".into());
        }
        let media_dir = Some(ctx.str("mediaDir")).filter(|d| !d.is_empty()).map(PathBuf::from);
        Ok(Self {
            app_id,
            secret,
            token_url: ctx.str_or("tokenUrl", TOKEN_URL),
            api: ctx.str_or("apiBase", API_BASE).trim_end_matches('/').to_string(),
            gateway_url: ctx.str("gatewayUrl"),
            intents: ctx.int("intents", INTENTS),
            markdown: ctx.str("msgFormat").eq_ignore_ascii_case("markdown"),
            // "" turns the acknowledgement off.
            ack: if ctx.value("ackMessage").is_some() { ctx.str_raw("ackMessage").trim().to_string() } else { DEFAULT_ACK.into() },
            media_dir,
            max_bytes: (ctx.int("downloadMaxBytes", 200 * 1024 * 1024).max(1024 * 1024)) as u64,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    C2c,
    Group,
    /// Guild direct message.
    Dm,
    /// Guild channel @ message.
    Channel,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::C2c => "c2c",
            Kind::Group => "group",
            Kind::Dm => "dm",
            Kind::Channel => "channel",
        }
    }

    /// From a reply target (stored `type`, else the chat id's prefix; plain
    /// ids are C2C, as nanobot assumes).
    fn of(target: &Target) -> Kind {
        match target.meta_str("type") {
            Some("group") => Kind::Group,
            Some("dm") => Kind::Dm,
            Some("channel") => Kind::Channel,
            Some(_) => Kind::C2c,
            None if target.chat_id.starts_with("dms:") => Kind::Dm,
            None if target.chat_id.starts_with("channel:") => Kind::Channel,
            None => Kind::C2c,
        }
    }

    /// How many replies QQ takes to one message, for how long (its
    /// documentation, December 2026), and how many of them stay reserved for
    /// the answer. (A group run by the bot's developer himself has 50, but
    /// nothing says which one that is. In guilds only the time counts.)
    fn replies(self) -> (u32, Duration, u32) {
        match self {
            Kind::C2c => (4, Duration::from_secs(60 * 60), 2),
            Kind::Group => (5, Duration::from_secs(60 * 60), 3),
            Kind::Dm | Kind::Channel => (u32::MAX, Duration::from_secs(5 * 60), 0),
        }
    }
}

/// The replies PUNI has sent to one message of a user.
struct Replies {
    since: Instant,
    used: u32,
    /// QQ has said that it takes no more, whatever was counted here.
    over: bool,
}

impl Replies {
    fn left(&self, kind: Kind, now: Instant) -> u32 {
        let (most, time, _) = kind.replies();
        if self.over || now.saturating_duration_since(self.since) >= time {
            return 0;
        }
        most.saturating_sub(self.used)
    }
}

/// What a message is to the few replies QQ takes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Use {
    /// The answer: all that are left are for it.
    Answer,
    /// Said by the way: left out when it cannot be a reply.
    Aside,
    /// Of our own accord. It takes none the answer may need; but where QQ
    /// refuses messages of our own, a reply is better than silence.
    Own,
}

/// Why a call failed: the error for the manager, and QQ's own code (0: none).
struct Refusal {
    error: SendError,
    code: i64,
}

impl From<SendError> for Refusal {
    fn from(error: SendError) -> Self {
        Self { error, code: 0 }
    }
}

/// QQ takes no (more) replies to that message: too many, too late, or it does
/// not know the message any more.
fn reply_over(code: i64) -> bool {
    matches!(code, 40034128 | 40034005 | 40034024 | 304103 | 304026 | 304027)
}

/// QQ has had a reply to that message under this `msg_seq`. It says nothing of
/// how many more it takes.
const NUMBER_USED: i64 = 40054005;

/// QQ takes no message of our own here: the bot may not, the user has switched
/// them off, or there were too many. Nothing of that changes within seconds.
fn own_refused(code: i64) -> bool {
    matches!(code, 40034100..=40034105 | 40054013 | 304022 | 304035 | 304045..=304050)
}

/// The same in words, for whoever waits for the message in vain.
fn no_own(why: &SendError) -> SendError {
    SendError::fatal(say!(
        "QQ lets the bot write here only in reply to a new message: its own messages are switched off there or used up for today. {why}",
        "QQ chỉ cho bot nhắn ở đây khi trả lời một tin mới: tin bot tự gửi đang bị tắt trong chat đó hoặc đã hết lượt hôm nay. {why}"
    ))
}

pub struct QQ {
    ctx: ChannelContext,
    cfg: Settings,
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// Passive replies to one message need distinct sequence numbers.
    seq: AtomicU64,
    seen: Mutex<VecDeque<String>>,
    /// By the id of the message they answer.
    replied: Mutex<HashMap<String, Replies>>,
    /// By chat, and whether PUNI speaks of its own accord: the last long text of
    /// the running turn that no reply was left for. The next answer brings it along.
    kept: Mutex<HashMap<(String, bool), String>>,
    /// The bot's user id (from READY), to strip its mentions.
    me: Mutex<Option<String>>,
    raw: reqwest::Client,
    chats: util::InOrder,
}

/// What survives a reconnect.
#[derive(Debug, Default, Clone, PartialEq)]
struct Session {
    id: Option<String>,
    seq: Option<u64>,
}

enum End {
    Stopped,
    Fatal(String),
    Retry(String, Option<Duration>),
}

fn retry(e: impl Into<String>) -> End {
    End::Retry(e.into(), None)
}

#[derive(Debug, PartialEq)]
enum CloseAction {
    Fatal(String),
    /// Identify again (session gone); `true`: also get a new token.
    Identify(bool),
    Resume,
}

fn close_action(code: u16) -> CloseAction {
    match code {
        4004 => CloseAction::Identify(true),
        4010..=4012 => CloseAction::Fatal(format!("QQ closed the gateway with code {code} (shard or version not accepted).")),
        4013 | 4014 => CloseAction::Fatal(format!("QQ refused the gateway intents (close code {code}): check `intents` and the bot's permissions on q.qq.com.")),
        4914 => CloseAction::Fatal("The QQ bot is offline: only its sandbox may use it (close code 4914). Publish the bot or add your chats to its sandbox on q.qq.com.".into()),
        4915 => CloseAction::Fatal("The QQ bot is banned (close code 4915).".into()),
        4006 | 4007 | 4009 | 4900..=4913 => CloseAction::Identify(false),
        _ => CloseAction::Resume,
    }
}

impl Session {
    fn login(&self, token: &str, intents: i64) -> Value {
        let token = format!("QQBot {token}");
        match &self.id {
            Some(id) => json!({ "op": 6, "d": { "token": token, "session_id": id, "seq": self.seq.unwrap_or(0) } }),
            None => json!({
                "op": 2,
                "d": { "token": token, "intents": intents, "shard": [0, 1], "properties": { "$os": "windows", "$browser": "punibot", "$device": "punibot" } },
            }),
        }
    }
}

struct Closed {
    code: Option<u16>,
    error: String,
}

async fn next_payload(socket: &mut ws::Ws) -> Result<Value, Closed> {
    loop {
        match socket.next().await {
            None => return Err(Closed { code: None, error: "the QQ gateway closed the connection".into() }),
            Some(Err(e)) => return Err(Closed { code: None, error: format!("QQ gateway connection failed: {e}") }),
            Some(Ok(Message::Text(t))) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    return Ok(v);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let code = frame.as_ref().map(|f| u16::from(f.code));
                let reason = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                return Err(Closed { code, error: format!("the QQ gateway closed the connection ({} {reason})", code.unwrap_or(0)) });
            }
            Some(Ok(_)) => {}
        }
    }
}

async fn send_ws(socket: &mut ws::Ws, payload: Value) -> Result<(), String> {
    socket.send(Message::Text(payload.to_string().into())).await.map_err(|e| format!("QQ gateway send failed: {e}"))
}

async fn close(socket: &mut ws::Ws) {
    let frame = CloseFrame { code: 4000.into(), reason: "".into() };
    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(Some(frame))).await;
}

impl QQ {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(15));
        if let Some(p) = ctx.proxy_url().and_then(|p| reqwest::Proxy::all(p).ok()) {
            b = b.proxy(p);
        }
        let raw = b.build().unwrap_or_else(|_| ctx.http.clone());
        // Each driver begins at another number, for QQ still knows those the
        // last one has used. Seconds do: it takes replies for an hour only.
        let seq = AtomicU64::new(chrono::Utc::now().timestamp().rem_euclid(60_000) as u64);
        Self { ctx, cfg, token: Default::default(), seq, seen: Mutex::default(), replied: Mutex::default(), kept: Mutex::default(), me: Mutex::default(), raw, chats: Default::default() }
    }

    /// The app access token (cached until 60 s before it expires).
    async fn token(&self) -> Result<String, SendError> {
        let mut slot = self.token.lock().await;
        if let Some((t, exp)) = slot.as_ref() {
            if Instant::now() < *exp {
                return Ok(t.clone());
            }
        }
        let body = json!({ "appId": self.cfg.app_id, "clientSecret": self.cfg.secret });
        let resp = self.ctx.http.post(&self.cfg.token_url).json(&body).timeout(Duration::from_secs(30)).send().await?;
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        match v.get("access_token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            Some(t) if status == 200 => {
                let ttl = id_string(v.get("expires_in")).parse::<u64>().unwrap_or(7200).saturating_sub(60).max(30);
                *slot = Some((t.to_string(), Instant::now() + Duration::from_secs(ttl)));
                Ok(t.to_string())
            }
            _ => Err(SendError::from_status(status, format!("QQ access token: HTTP {status} {}", api_error(&v)))),
        }
    }

    async fn api(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, SendError> {
        self.call(method, path, body).await.map_err(|r| r.error)
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, Refusal> {
        let token = self.token().await?;
        let mut req = self
            .ctx
            .http
            .request(method, format!("{}{path}", self.cfg.api))
            .header("Authorization", format!("QQBot {token}"))
            .header("X-Union-Appid", &self.cfg.app_id)
            .timeout(Duration::from_secs(60));
        if let Some(b) = body {
            // (A file travels in the body.)
            let file = b["file_data"].as_str().map_or(0, str::len);
            req = req.json(&b).timeout(util::time_for(file as u64));
        }
        let resp = req.send().await.map_err(SendError::from)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 401 {
            // The token expired early: get a new one and retry.
            *self.token.lock().await = None;
            return Err(SendError::retry(format!("QQ HTTP 401 {}", api_error(&v))).into());
        }
        if !(200..300).contains(&status) {
            return Err(Refusal { error: SendError::from_status(status, format!("QQ HTTP {status} {}", api_error(&v))), code: error_code(&v) });
        }
        Ok(v)
    }

    async fn gateway_url(&self) -> Result<String, End> {
        if !self.cfg.gateway_url.is_empty() {
            return Ok(self.cfg.gateway_url.clone());
        }
        match self.api(Method::GET, "/gateway/bot", None).await {
            Ok(v) => v.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string).ok_or_else(|| retry("QQ returned no gateway URL")),
            Err(e) if e.retryable => Err(retry(format!("cannot reach QQ: {e}"))),
            Err(e) => Err(End::Fatal(format!("QQ rejected the bot ({e})."))),
        }
    }

    async fn connection(self: &Arc<Self>, session: &mut Session, stop: &mut Stop, ready: &mut bool) -> End {
        let url = tokio::select! {
            r = self.gateway_url() => match r { Ok(u) => u, Err(e) => return e },
            _ = stop.wait() => return End::Stopped,
        };
        let proxy = self.ctx.proxy_url();
        let mut socket = tokio::select! {
            r = ws::connect(&url, proxy.as_deref(), Duration::from_secs(30)) => match r {
                Ok(s) => s,
                Err(e) => return retry(format!("cannot connect to the QQ gateway: {e}")),
            },
            _ = stop.wait() => return End::Stopped,
        };
        let hello = tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(30), next_payload(&mut socket)) => r,
            _ = stop.wait() => return End::Stopped,
        };
        let interval = match hello {
            Ok(Ok(p)) if p.get("op").and_then(Value::as_u64) == Some(10) => p.pointer("/d/heartbeat_interval").and_then(Value::as_u64).unwrap_or(41_250).clamp(1000, 600_000),
            Ok(Ok(_)) => return retry("the QQ gateway did not start with HELLO"),
            Ok(Err(c)) => return self.on_closed(c, session),
            Err(_) => return retry("no HELLO from the QQ gateway"),
        };
        let token = match self.token().await {
            Ok(t) => t,
            Err(e) if e.retryable => return retry(e.message),
            Err(e) => return End::Fatal(format!("QQ rejected the AppID / AppSecret ({e}).")),
        };
        if let Err(e) = send_ws(&mut socket, session.login(&token, self.cfg.intents)).await {
            return retry(e);
        }
        let interval = Duration::from_millis(interval);
        let mut next_beat = Instant::now() + interval;
        let mut acked = true;
        loop {
            tokio::select! {
                _ = stop.wait() => {
                    close(&mut socket).await;
                    return End::Stopped;
                }
                _ = tokio::time::sleep_until(next_beat) => {
                    if !acked {
                        close(&mut socket).await;
                        return retry("no heartbeat ACK from QQ (zombie connection)");
                    }
                    acked = false;
                    next_beat = Instant::now() + interval;
                    if let Err(e) = send_ws(&mut socket, json!({ "op": 1, "d": session.seq })).await {
                        return retry(e);
                    }
                }
                p = next_payload(&mut socket) => {
                    let p = match p {
                        Ok(p) => p,
                        Err(c) => return self.on_closed(c, session),
                    };
                    if let Some(s) = p.get("s").and_then(Value::as_u64) {
                        session.seq = Some(s);
                    }
                    let d = p.get("d").cloned().unwrap_or(Value::Null);
                    match p.get("op").and_then(Value::as_u64) {
                        Some(0) => match p.get("t").and_then(Value::as_str).unwrap_or("") {
                            "READY" => {
                                session.id = d.get("session_id").and_then(Value::as_str).map(str::to_string);
                                let user = d.get("user").cloned().unwrap_or(Value::Null);
                                *self.me.lock().unwrap() = Some(id_string(user.get("id"))).filter(|s| !s.is_empty());
                                let name = user.get("username").and_then(Value::as_str).unwrap_or(&self.cfg.app_id);
                                self.ctx.set_connected(Some(format!("bot {name}")));
                                *ready = true;
                            }
                            "RESUMED" => {
                                self.ctx.set_connected(None);
                                *ready = true;
                            }
                            t => self.dispatch(t, d),
                        },
                        Some(1) => {
                            if let Err(e) = send_ws(&mut socket, json!({ "op": 1, "d": session.seq })).await {
                                return retry(e);
                            }
                        }
                        Some(7) => {
                            close(&mut socket).await;
                            return End::Retry("QQ asked to reconnect".into(), Some(Duration::ZERO));
                        }
                        Some(9) => {
                            *session = Session::default();
                            close(&mut socket).await;
                            return End::Retry("QQ invalidated the session".into(), Some(Duration::from_secs(2)));
                        }
                        Some(11) => acked = true,
                        _ => {}
                    }
                }
            }
        }
    }

    fn on_closed(&self, c: Closed, session: &mut Session) -> End {
        match c.code.map(close_action) {
            Some(CloseAction::Fatal(e)) => End::Fatal(e),
            Some(CloseAction::Identify(new_token)) => {
                *session = Session::default();
                if new_token {
                    if let Ok(mut t) = self.token.try_lock() {
                        *t = None;
                    }
                }
                retry(c.error)
            }
            _ => retry(c.error),
        }
    }

    fn dispatch(self: &Arc<Self>, t: &str, d: Value) {
        let kind = match t {
            "C2C_MESSAGE_CREATE" => Kind::C2c,
            "GROUP_AT_MESSAGE_CREATE" => Kind::Group,
            "DIRECT_MESSAGE_CREATE" => Kind::Dm,
            "AT_MESSAGE_CREATE" => Kind::Channel,
            _ => return,
        };
        let me = self.me.lock().unwrap().clone();
        let Some(r) = parse_event(kind, &d, me.as_deref()) else { return };
        let (chat, words) = (r.chat_id.clone(), r.text.clone());
        self.chats.run(&chat, &words, |place| self.clone().on_message(kind, r, place));
    }

    async fn on_message(self: Arc<Self>, kind: Kind, r: Received, place: util::Place) {
        {
            let mut seen = self.seen.lock().unwrap();
            if seen.contains(&r.id) {
                return;
            }
            seen.push_back(r.id.clone());
            while seen.len() > SEEN_MAX {
                seen.pop_front();
            }
        }
        let mut meta = json!({ "type": kind.as_str(), "msg_id": r.id });
        if !r.guild_id.is_empty() {
            meta["guild_id"] = json!(r.guild_id);
        }
        let target = Target { chat_id: r.chat_id.clone(), meta: meta.clone() };
        let dm = matches!(kind, Kind::C2c | Kind::Dm);
        let ch: Arc<dyn Channel> = self.clone();
        // Check first: no downloads or acknowledgement for strangers. In
        // private chats they get a pairing code; in groups nothing.
        if !self.ctx.is_allowed(&r.user) {
            if dm {
                let msg = Inbound { sender_id: r.user, chat_id: r.chat_id, is_dm: true, meta, authorized: Some(false), ..Default::default() };
                self.ctx.receive(ch, msg).await;
            }
            return;
        }
        // From now on QQ's time for replies runs.
        self.replies(&r.id, |_| ());
        let mut text = r.text;
        let mut media = Vec::new();
        let mut failed = Vec::new();
        for (url, name) in &r.attachments {
            match self.download(url, name).await {
                Ok(p) => media.push(p),
                Err(e) => {
                    eprintln!("qq: attachment download failed: {e}");
                    failed.push(format!("- {}: [download failed]", if name.is_empty() { url } else { name }));
                }
            }
        }
        if text.is_empty() && !media.is_empty() {
            text = if media.iter().any(|p| is_image_name(&p.to_string_lossy())) { "[Image]".into() } else { "[File]".into() };
        }
        if !failed.is_empty() {
            text = format!("{text}\n\nReceived files:\n{}", failed.join("\n")).trim().to_string();
        }
        if text.is_empty() && media.is_empty() {
            return;
        }
        if !self.cfg.ack.is_empty() {
            if let Err(e) = self.aside(&target, &self.cfg.ack, Some(&r.id)).await {
                eprintln!("qq: acknowledgement failed: {e}");
            }
        }
        let msg = Inbound { sender_id: r.user, chat_id: r.chat_id, text, media, is_dm: dm, meta, authorized: Some(true), ..Default::default() };
        if util::calls_off(&self.ctx, &*self, &msg, &place).await || !place.goes_on() {
            return;
        }
        self.ctx.receive(ch, msg).await;
    }

    /// Download an attachment (public addresses only, no redirects).
    async fn download(&self, url: &str, hint: &str) -> Result<PathBuf, String> {
        let url = if url.starts_with("//") { format!("https:{url}") } else { url.to_string() };
        punibot_core::tools::web::resolve_url_target(&url, false, &[]).await?;
        let resp = self.raw.get(&url).timeout(Duration::from_secs(120)).send().await.map_err(|e| e.to_string())?;
        if resp.status().as_u16() != 200 {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        let name = download_name(&url, hint, &ctype);
        let dir = self.cfg.media_dir.clone().unwrap_or_else(|| self.ctx.media_dir());
        tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
        let target = util::unique_path(&dir, &name);
        let part = target.with_extension(format!("{}.part", target.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default()));
        let result = async {
            let mut file = tokio::fs::File::create(&part).await.map_err(|e| e.to_string())?;
            let mut body = resp.bytes_stream();
            let mut total = 0u64;
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|e| e.to_string())?;
                total += chunk.len() as u64;
                if total > self.cfg.max_bytes {
                    return Err(format!("larger than downloadMaxBytes ({})", self.cfg.max_bytes));
                }
                file.write_all(&chunk).await.map_err(|e| e.to_string())?;
            }
            file.flush().await.map_err(|e| e.to_string())
        }
        .await;
        // (Only a whole file gets its name: a cut-off one would pass for it.)
        let result = match result {
            Ok(()) => tokio::fs::rename(&part, &target).await.map_err(|e| e.to_string()),
            failed => failed,
        };
        if let Err(e) = result {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e);
        }
        Ok(target)
    }

    /// Where messages to this target go.
    fn messages_path(kind: Kind, target: &Target) -> String {
        let id = |prefix: &str| urlencoding::encode(target.chat_id.strip_prefix(prefix).unwrap_or(&target.chat_id)).into_owned();
        match kind {
            Kind::C2c => format!("/v2/users/{}/messages", id("")),
            Kind::Group => format!("/v2/groups/{}/messages", id("")),
            Kind::Dm => format!("/dms/{}/messages", target.meta_str("guild_id").map(|g| urlencoding::encode(g).into_owned()).unwrap_or_else(|| id("dms:"))),
            Kind::Channel => format!("/channels/{}/messages", id("channel:")),
        }
    }

    /// Looks at, or changes, what is known of the replies to this message. One
    /// that is not known (PUNI has been started anew) counts as just come: QQ
    /// says so when it is not.
    fn replies<T>(&self, msg_id: &str, look: impl FnOnce(&mut Replies) -> T) -> T {
        let now = Instant::now();
        let mut all = self.replied.lock().unwrap();
        all.retain(|_, r| now.saturating_duration_since(r.since) < REPLIES_KEPT);
        let known = all.entry(msg_id.to_string()).or_insert(Replies { since: now, used: 0, over: false });
        look(known)
    }

    /// Posts a reply, and once more under the next number when QQ has had one
    /// under this number (of the driver that ran before this one).
    async fn reply(&self, path: &str, mut body: Value) -> Result<Value, Refusal> {
        let sent = self.call(Method::POST, path, Some(body.clone())).await;
        if !matches!(&sent, Err(r) if r.code == NUMBER_USED) {
            return sent;
        }
        if let Some(seq) = body.get_mut("msg_seq") {
            *seq = json!(self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        }
        self.call(Method::POST, path, Some(body)).await
    }

    /// Posts a message. One made as a reply (`msg_id`) goes out as such while
    /// QQ takes one more, else as a message of our own. QQ takes few of those
    /// in guilds, and none where the user does not want them, so they are not
    /// spent on what is only said by the way (`Use::Aside`): `false` if that was
    /// left out.
    async fn post(&self, kind: Kind, target: &Target, body: Value, how: Use) -> Result<bool, SendError> {
        let path = Self::messages_path(kind, target);
        let Some(id) = body.get("msg_id").and_then(Value::as_str).map(str::to_string) else {
            return match self.call(Method::POST, &path, Some(body)).await {
                Ok(_) => Ok(true),
                Err(r) if own_refused(r.code) => Err(no_own(&r.error)),
                Err(r) => Err(r.error),
            };
        };
        let kept = if how == Use::Own { kind.replies().2 } else { 0 };
        // (Counted before it is sent: QQ may count what it fails to deliver. How
        // old a message is that PUNI does not remember, nobody can say.)
        let free = (how != Use::Own || self.remembers(&id))
            && self.replies(&id, |r| {
                let free = r.left(kind, Instant::now()) > kept;
                r.used = r.used.saturating_add(u32::from(free));
                free
            });
        if free {
            match self.reply(&path, body.clone()).await {
                Ok(_) => return Ok(true),
                Err(r) if reply_over(r.code) => self.replies(&id, |r| r.over = true),
                Err(r) if r.code == NUMBER_USED => {}
                Err(r) => return Err(r.error),
            }
        }
        if how == Use::Aside {
            return Ok(false);
        }
        let mut own = body.clone();
        if let Some(fields) = own.as_object_mut() {
            fields.remove("msg_id");
        }
        if let Some(seq) = own.get_mut("msg_seq") {
            *seq = json!(self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        }
        let Err(refused) = self.call(Method::POST, &path, Some(own)).await else { return Ok(true) };
        if !own_refused(refused.code) {
            return Err(refused.error);
        }
        // Our count can be too strict: a group may have 50 replies, and QQ may
        // not have counted what failed. Only its own word is the last one.
        if !self.replies(&id, |r| r.over) {
            match self.reply(&path, body).await {
                Ok(_) => return Ok(true),
                Err(r) if reply_over(r.code) => self.replies(&id, |r| r.over = true),
                Err(r) => return Err(r.error),
            }
        }
        // Never tried again, whatever the HTTP status: it would be refused once
        // more, after all that has arrived of this answer had been sent anew.
        Err(no_own(&refused.error))
    }

    /// Whether anything is known of the replies to this message.
    fn remembers(&self, msg_id: &str) -> bool {
        self.replied.lock().unwrap().contains_key(msg_id)
    }

    /// Says what the answer can do without (acknowledgement, progress, tool
    /// lines), if that leaves the answer its share of the replies. Returns what
    /// was left out.
    async fn aside(&self, target: &Target, text: &str, msg_id: Option<&str>) -> Result<String, SendError> {
        let Some(id) = msg_id else { return Ok(text.to_string()) };
        let kind = Kind::of(target);
        let (_, _, reserved) = kind.replies();
        let parts = split_message(text, MAX_TEXT, false);
        if self.replies(id, |r| r.left(kind, Instant::now())) < reserved + parts.len() as u32 {
            return Ok(text.to_string());
        }
        for (i, part) in parts.iter().enumerate() {
            match self.post_text(target, part, msg_id, Use::Aside).await {
                Ok(true) => {}
                Ok(false) => return Ok(parts[i..].join("\n")),
                // What is there already must not come again: only the rest is left out.
                Err(e) if i > 0 => {
                    eprintln!("qq: {e}");
                    return Ok(parts[i..].join("\n"));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(String::new())
    }

    async fn post_text(&self, target: &Target, text: &str, msg_id: Option<&str>, how: Use) -> Result<bool, SendError> {
        let kind = Kind::of(target);
        let body = match kind {
            Kind::C2c | Kind::Group => {
                let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                text_body(text, self.cfg.markdown, msg_id, seq)
            }
            Kind::Dm | Kind::Channel => {
                let mut b = json!({ "content": text });
                if let Some(id) = msg_id {
                    b["msg_id"] = json!(id);
                }
                b
            }
        };
        self.post(kind, target, body, how).await
    }

    /// Upload a file (base64) and send it as a rich media message.
    async fn send_media(&self, target: &Target, path: &Path, msg_id: Option<&str>, how: Use) -> Result<(), SendError> {
        let kind = Kind::of(target);
        if !matches!(kind, Kind::C2c | Kind::Group) {
            return Err(SendError::fatal("attachments are only supported in C2C and group chats"));
        }
        let data = std::fs::read(path).map_err(|e| SendError::fatal(format!("cannot be read: {e}")))?;
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let body = upload_body(&name, &data);
        let files = Self::messages_path(kind, target).replace("/messages", "/files");
        let answer = self.api(Method::POST, &files, Some(body)).await?;
        let info = answer.get("file_info").filter(|v| !v.is_null()).cloned().ok_or_else(|| SendError::fatal("QQ media upload returned no file_info"))?;
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut msg = json!({ "msg_type": 7, "media": { "file_info": info }, "msg_seq": seq });
        if let Some(id) = msg_id {
            msg["msg_id"] = json!(id);
        }
        self.post(kind, target, msg, how).await.map(|_| ())
    }
}

#[async_trait]
impl Channel for QQ {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut session = Session::default();
        let mut failures = 0u32;
        loop {
            let mut ready = false;
            let end = self.connection(&mut session, &mut stop, &mut ready).await;
            if ready {
                failures = 0;
            }
            match end {
                End::Stopped => return Ok(()),
                End::Fatal(e) => return Err(e),
                End::Retry(e, delay) => {
                    eprintln!("qq: {e}; reconnecting");
                    self.ctx.set_reconnecting(&e);
                    if !stop.sleep(delay.unwrap_or_else(|| util::backoff(failures))).await {
                        return Ok(());
                    }
                    failures += 1;
                }
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let msg_id = msg.target.meta_str("msg_id");
        let how = if msg.proactive { Use::Own } else { Use::Answer };
        let turn = (msg.target.chat_id.clone(), msg.proactive);
        if matches!(msg.kind, OutKind::Progress | OutKind::ToolHint) {
            let msg_id = msg_id.filter(|id| how != Use::Own || self.remembers(id));
            let left_out = self.aside(&msg.target, msg.text.trim(), msg_id).await?;
            // The model often writes its answer beside a last small call
            // (`memory`, `cron`) and says only "Done." behind it.
            if msg.kind == OutKind::Progress && left_out.chars().count() >= WHOLE_ANSWER {
                self.kept.lock().unwrap().insert(turn, left_out);
            }
            return Ok(());
        }
        let answers = msg.kind == OutKind::Answer;
        let kept = self.kept.lock().unwrap().get(&turn).filter(|_| answers).cloned();
        let mut parts = util::Parts::new();
        for p in &msg.media {
            while parts.file(p, self.send_media(&msg.target, p, msg_id, how).await).await {}
        }
        let mut text = with_kept(kept.as_deref(), msg.text.trim());
        for row in &msg.buttons {
            text.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        let text = text.trim();
        if text.is_empty() {
            return parts.end();
        }
        let kind = Kind::of(&msg.target);
        let left = msg_id.filter(|_| how != Use::Own).map_or(u32::MAX, |id| self.replies(id, |r| r.left(kind, Instant::now())));
        // (Each try counts as a reply: QQ may have counted the one that failed.)
        let mut sent = Ok(());
        'pieces: for part in pieces(text, left, self.cfg.markdown) {
            loop {
                match parts.piece(&part, self.post_text(&msg.target, &part, msg_id, how).await.map(|_| ())).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        sent = Err(e);
                        break 'pieces;
                    }
                }
            }
        }
        if answers && (sent.is_ok() || parts.has_said()) {
            // (Only now: an answer that failed is sent again, with that text.)
            self.kept.lock().unwrap().remove(&turn);
        }
        sent.and_then(|_| parts.end())
    }

    /// What was kept for the answer of a turn that never gave one (stopped,
    /// failed) is none of the next turn's. A message that comes while a turn
    /// runs starts no turn, and changes nothing here.
    async fn turn_started(&self, target: &Target) {
        self.kept.lock().unwrap().retain(|(chat, _), _| *chat != target.chat_id);
    }
}

// ---------------------------------------------------------------------------
// Messages

fn api_error(v: &Value) -> String {
    let msg = v.get("message").and_then(Value::as_str).unwrap_or("");
    match v.get("code").or(v.get("err_code")).filter(|c| !c.is_null()) {
        Some(c) => format!("{msg} (code {c})"),
        None => msg.to_string(),
    }
}

/// The code in an error of QQ (0: none).
fn error_code(v: &Value) -> i64 {
    ["err_code", "code"].iter().find_map(|k| id_string(v.get(*k)).parse::<i64>().ok().filter(|c| *c != 0)).unwrap_or(0)
}

/// The answer behind the text that no reply was left for, when that is the
/// longer one: then it was hardly said by the way. Not twice, though, if the
/// answer says it again.
fn with_kept(kept: Option<&str>, answer: &str) -> String {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    match kept {
        Some(kept) if kept.chars().count() > answer.chars().count() && !flat(answer).contains(&flat(kept)) => format!("{kept}\n\n{answer}"),
        _ => answer.to_string(),
    }
}

/// An answer as the messages it is sent in. When the cuts between paragraphs
/// make more of them than there are replies left, it is cut at the ends of
/// lines, or of words, into as few as can hold it. A line of code keeps its place.
fn pieces(text: &str, left: u32, markdown: bool) -> Vec<String> {
    let nice = split_message(text, MAX_TEXT, false);
    // (In Markdown a code block has to be closed at a cut, which only those do.)
    if nice.len() as u32 <= left.max(1) || (markdown && text.contains("```")) {
        return nice;
    }
    let at = |s: &str, n: usize| s.char_indices().nth(n).map_or(s.len(), |(i, _)| i);
    let mut few = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let chars = rest.chars().count();
        // This one has to hold at least what the others have no room for.
        let others = chars.div_ceil(MAX_TEXT) - 1;
        let (least, most) = (at(rest, chars - others * MAX_TEXT), at(rest, MAX_TEXT));
        let room = &rest[least..most];
        let cut = room.rfind('\n').or_else(|| room.rfind(' ')).map_or(most, |i| least + i);
        // (Of nothing but blanks QQ takes no message.)
        few.extend(Some(rest[..cut].trim_end()).filter(|piece| !piece.is_empty()).map(str::to_string));
        let in_code = open_fence(&text[..text.len() - rest.len() + cut]).is_some();
        rest = &rest[cut + gap(&rest[cut..], in_code)..];
    }
    if few.len() < nice.len() {
        few
    } else {
        nice
    }
}

fn text_body(text: &str, markdown: bool, msg_id: Option<&str>, seq: u64) -> Value {
    let mut b = if markdown { json!({ "msg_type": 2, "markdown": { "content": text } }) } else { json!({ "msg_type": 0, "content": text }) };
    b["msg_seq"] = json!(seq);
    if let Some(id) = msg_id {
        b["msg_id"] = json!(id);
    }
    b
}

fn is_image_name(name: &str) -> bool {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" | "svg")
}

/// Upload request; file names only for files (images with a name show up
/// as file attachments).
fn upload_body(name: &str, data: &[u8]) -> Value {
    let image = is_image_name(name);
    let mut b = json!({
        "file_type": if image { FILE_TYPE_IMAGE } else { FILE_TYPE_FILE },
        "file_data": base64::engine::general_purpose::STANDARD.encode(data),
        "srv_send_msg": false,
    });
    if !image {
        b["file_name"] = json!(name);
    }
    b
}

/// The local name for a downloaded attachment.
fn download_name(url: &str, hint: &str, ctype: &str) -> String {
    let ext_of = |s: &str| Path::new(s).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let url_path = reqwest::Url::parse(url).map(|u| u.path().to_string()).unwrap_or_default();
    let mut ext = ext_of(&url_path);
    if ext.is_empty() {
        ext = ext_of(hint);
    }
    if ext.is_empty() {
        ext = [("png", ".png"), ("jpeg", ".jpg"), ("jpg", ".jpg"), ("gif", ".gif"), ("webp", ".webp"), ("pdf", ".pdf")]
            .iter()
            .find(|(k, _)| ctype.contains(k))
            .map(|(_, e)| e.to_string())
            .unwrap_or_else(|| ".bin".into());
    }
    let safe = Path::new(hint.trim()).file_name().map(|n| n.to_string_lossy().trim_matches(['.', '_', ' ']).to_string()).unwrap_or_default();
    match safe {
        s if s.is_empty() => format!("qq_file_{}{ext}", chrono::Utc::now().timestamp_millis()),
        s if Path::new(&s).extension().is_none() => format!("{s}{ext}"),
        s => s,
    }
}

/// The text of the message the sender quoted: `message_scene.ext` holds
/// `ref_msg_idx=X`, the `msg_elements` entry with `msg_idx == X` has it.
fn quoted_content(d: &Value) -> Option<String> {
    let idx = d
        .pointer("/message_scene/ext")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|e| e.split_once('='))
        .rfind(|(k, _)| *k == "ref_msg_idx")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())?;
    let el = d.get("msg_elements")?.as_array()?.iter().find(|e| e.get("msg_idx").and_then(Value::as_str) == Some(idx))?;
    let text = el.get("content")?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    Some(if text.chars().count() > QUOTE_MAX { format!("{}...", text.chars().take(QUOTE_MAX).collect::<String>()) } else { text.to_string() })
}

#[derive(Debug, PartialEq)]
struct Received {
    id: String,
    chat_id: String,
    user: String,
    guild_id: String,
    text: String,
    /// (url, file name)
    attachments: Vec<(String, String)>,
}

fn parse_event(kind: Kind, d: &Value, me: Option<&str>) -> Option<Received> {
    let s = |p: &str| id_string(d.pointer(p));
    let id = s("/id");
    let (user, chat_id, guild_id) = match kind {
        Kind::C2c => {
            let user = Some(s("/author/user_openid")).filter(|u| !u.is_empty()).unwrap_or_else(|| s("/author/id"));
            (user.clone(), user, String::new())
        }
        Kind::Group => {
            let user = Some(s("/author/member_openid")).filter(|u| !u.is_empty()).unwrap_or_else(|| s("/author/id"));
            let group = Some(s("/group_openid")).filter(|g| !g.is_empty()).unwrap_or_else(|| s("/group_id"));
            (user, group, String::new())
        }
        Kind::Dm => {
            let guild = s("/guild_id");
            (s("/author/id"), if guild.is_empty() { String::new() } else { format!("dms:{guild}") }, guild)
        }
        Kind::Channel => {
            let channel = s("/channel_id");
            (s("/author/id"), if channel.is_empty() { String::new() } else { format!("channel:{channel}") }, s("/guild_id"))
        }
    };
    if id.is_empty() || user.is_empty() || chat_id.is_empty() {
        return None;
    }
    let mut text = d.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    if kind == Kind::Channel {
        if let Some(me) = me {
            text = text.replace(&format!("<@!{me}>"), "").replace(&format!("<@{me}>"), "");
        }
    }
    let mut text = text.trim().to_string();
    if let Some(q) = quoted_content(d) {
        text = with_quote(&format!("[Reply to: {q}]"), &text);
    }
    let attachments = d
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let url = a.get("url").and_then(Value::as_str).filter(|u| !u.is_empty())?;
            Some((url.to_string(), a.get("filename").and_then(Value::as_str).unwrap_or("").to_string()))
        })
        .collect();
    Some(Received { id, chat_id, user, guild_id, text, attachments })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_parse() {
        let c2c = parse_event(Kind::C2c, &json!({ "id": "m1", "author": { "user_openid": "U1" }, "content": " hi " }), None).unwrap();
        assert_eq!((c2c.chat_id.as_str(), c2c.user.as_str(), c2c.text.as_str()), ("U1", "U1", "hi"));

        let group = parse_event(
            Kind::Group,
            &json!({ "id": "m2", "group_openid": "G1", "author": { "member_openid": "M1" }, "content": " yo",
                     "attachments": [{ "url": "https://x/a.png", "filename": "a.png", "content_type": "image/png" }, { "url": "" }] }),
            None,
        )
        .unwrap();
        assert_eq!((group.chat_id.as_str(), group.user.as_str()), ("G1", "M1"));
        assert_eq!(group.attachments, vec![("https://x/a.png".to_string(), "a.png".to_string())]);

        let dm = parse_event(Kind::Dm, &json!({ "id": "m3", "guild_id": "99", "author": { "id": "7" }, "content": "dm" }), None).unwrap();
        assert_eq!((dm.chat_id.as_str(), dm.guild_id.as_str()), ("dms:99", "99"));
        let ch = parse_event(Kind::Channel, &json!({ "id": "m4", "channel_id": "5", "author": { "id": "7" }, "content": "<@!42> hello" }), Some("42")).unwrap();
        assert_eq!((ch.chat_id.as_str(), ch.text.as_str()), ("channel:5", "hello"));
        assert!(parse_event(Kind::C2c, &json!({ "author": { "user_openid": "U" } }), None).is_none());
        assert!(parse_event(Kind::Group, &json!({ "id": "x", "author": {} }), None).is_none());
    }

    #[test]
    fn quotes() {
        let d = json!({
            "message_scene": { "ext": ["a=b", "ref_msg_idx=REFIDX_2", 5] },
            "msg_elements": [{ "msg_idx": "REFIDX_1", "content": "first" }, { "msg_idx": "REFIDX_2", "content": " quoted " }],
        });
        assert_eq!(quoted_content(&d).as_deref(), Some("quoted"));
        let r = parse_event(Kind::C2c, &json!({ "id": "q", "author": { "user_openid": "U" }, "content": "and?", "message_scene": d["message_scene"], "msg_elements": d["msg_elements"] }), None).unwrap();
        assert_eq!(r.text, "[Reply to: quoted]\nand?");
        // A command stays one, whatever it answers.
        for (words, text) in [(" /stop ", "/stop"), ("/new", "/new"), ("/goal do it", "/goal do it\n[Reply to: quoted]"), ("", "[Reply to: quoted]")] {
            let r = parse_event(Kind::Group, &json!({ "id": "q", "group_openid": "G", "author": { "member_openid": "M" }, "content": words, "message_scene": d["message_scene"], "msg_elements": d["msg_elements"] }), None).unwrap();
            assert_eq!(r.text, text, "{words}");
        }
        assert_eq!(quoted_content(&json!({ "message_scene": { "ext": ["ref_msg_idx=X"] }, "msg_elements": [] })), None);
        assert_eq!(quoted_content(&json!({ "message_scene": { "ext": ["ref_msg_idx=X"] }, "msg_elements": [{ "msg_idx": "X", "content": "  " }] })), None);
        assert_eq!(quoted_content(&json!({ "message_scene": "bad" })), None);
        let long = json!({ "message_scene": { "ext": ["ref_msg_idx=X"] }, "msg_elements": [{ "msg_idx": "X", "content": "x".repeat(5000) }] });
        assert_eq!(quoted_content(&long).unwrap().chars().count(), QUOTE_MAX + 3);
    }

    #[test]
    fn bodies() {
        assert_eq!(text_body("hi", false, Some("m"), 3), json!({ "msg_type": 0, "content": "hi", "msg_seq": 3, "msg_id": "m" }));
        assert_eq!(text_body("hi", true, None, 4), json!({ "msg_type": 2, "markdown": { "content": "hi" }, "msg_seq": 4 }));
        let img = upload_body("a.PNG", b"x");
        assert_eq!((img["file_type"].as_u64(), img.get("file_name")), (Some(1), None));
        let file = upload_body("a.pdf", b"x");
        assert_eq!((file["file_type"].as_u64(), file["file_name"].as_str(), file["file_data"].as_str()), (Some(4), Some("a.pdf"), Some("eA==")));
        let t = |chat: &str, meta: Value| Target { chat_id: chat.into(), meta };
        assert_eq!(QQ::messages_path(Kind::of(&t("G", json!({ "type": "group" }))), &t("G", Value::Null)), "/v2/groups/G/messages");
        assert_eq!(QQ::messages_path(Kind::of(&t("U", Value::Null)), &t("U", Value::Null)), "/v2/users/U/messages");
        assert_eq!(Kind::of(&t("dms:9", Value::Null)), Kind::Dm);
        assert_eq!(QQ::messages_path(Kind::Dm, &t("dms:9", Value::Null)), "/dms/9/messages");
        assert_eq!(QQ::messages_path(Kind::Channel, &t("channel:5", Value::Null)), "/channels/5/messages");
    }

    #[test]
    fn replies_run_out() {
        let since = Instant::now();
        let left = |kind, used, over, minutes: u64| Replies { since, used, over }.left(kind, since + Duration::from_secs(minutes * 60));
        assert_eq!((left(Kind::C2c, 0, false, 0), left(Kind::C2c, 3, false, 59), left(Kind::C2c, 4, false, 1)), (4, 1, 0));
        assert_eq!((left(Kind::Group, 0, false, 0), left(Kind::Group, 5, false, 0), left(Kind::Group, 9, false, 0)), (5, 0, 0));
        // An hour in chats and groups, five minutes in guilds, where nothing is counted.
        assert_eq!((left(Kind::C2c, 0, false, 60), left(Kind::Group, 0, false, 60)), (0, 0));
        assert!(left(Kind::Dm, 500, false, 4) > 1000 && left(Kind::Channel, 500, false, 4) > 1000);
        assert_eq!((left(Kind::Dm, 0, false, 5), left(Kind::Channel, 0, false, 5)), (0, 0));
        // QQ's word counts for more than ours.
        assert_eq!((left(Kind::C2c, 0, true, 0), left(Kind::Dm, 0, true, 0)), (0, 0));

        assert_eq!(error_code(&json!({ "err_code": 40034128, "message": "x", "trace_id": "t" })), 40034128);
        assert_eq!(error_code(&json!({ "code": 304027, "message": "x" })), 304027);
        assert_eq!((error_code(&json!({ "err_code": 0, "code": "40034005" })), error_code(&Value::Null)), (40034005, 0));
        assert!(reply_over(40034128) && reply_over(40034005) && !reply_over(NUMBER_USED) && !reply_over(40034100) && !reply_over(40034006) && !reply_over(0));
        assert!(own_refused(40034100) && own_refused(40034105) && !own_refused(40034128) && !own_refused(50055002) && !own_refused(0));
    }

    #[test]
    fn a_text_that_was_left_out_goes_in_front_of_a_shorter_answer() {
        for (kept, answer, sent) in [
            (None, "Done.", "Done."),
            (Some("It rains in Hanoi."), "Done.", "It rains in Hanoi.\n\nDone."),
            // As long or longer: the answer stands for itself.
            (Some("It rains."), "It is dry.", "It is dry."),
            (Some("It rains."), "It snows.", "It snows."),
            // It says the same again, only without the blank line.
            (Some("It rains:\n\n\n- all day"), "It rains:\n- all day", "It rains:\n- all day"),
        ] {
            assert_eq!(with_kept(kept, answer), sent, "{kept:?} / {answer}");
        }
    }

    #[test]
    fn answers_are_cut_into_few_pieces() {
        let words = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let same = |parts: &[String], text: &str| {
            assert!(parts.iter().all(|p| !p.is_empty() && p.chars().count() <= MAX_TEXT), "{:?}", parts.iter().map(|p| p.chars().count()).collect::<Vec<_>>());
            assert_eq!(words(&parts.join("\n")), words(text));
        };
        // A short beginning, then a long list: nice cuts make three of it.
        let list: String = (0..180).map(|i| format!("- mục số {i} của danh sách\n")).collect();
        let text = format!("{}\n\n{}", "mở đầu ".repeat(280).trim(), list.trim());
        let nice = pieces(&text, 9, false);
        assert_eq!((nice.len(), text.chars().count().div_ceil(MAX_TEXT)), (3, 2));
        assert_eq!(nice, split_message(&text, MAX_TEXT, false));
        let few = pieces(&text, 2, false);
        assert_eq!(few.len(), 2);
        same(&few, &text);
        assert!(few[1].starts_with("- mục số"), "cut at the end of a line: {:.40}", few[1]);
        // With none left it is still as few as possible, of messages of our own.
        assert_eq!(pieces(&text, 0, false), few);
        // Nothing to cut at, and just as much as fits.
        let solid = "字".repeat(MAX_TEXT * 2);
        assert_eq!(pieces(&solid, 2, false).iter().map(|p| p.chars().count()).collect::<Vec<_>>(), [MAX_TEXT, MAX_TEXT]);
        // Lines of code keep their blanks at a cut, and an empty line stays one.
        let line = |i: usize| format!("    if x == {i}:\n        y = {i}\n{}", if i % 9 == 0 { "\n" } else { "" });
        let program: String = (0..180).map(line).collect();
        for before in 290..310 {
            let text = format!("{}\n\n```python\ndef f(x):\n{}\n```", "mở đầu ".repeat(before).trim(), program.trim_end());
            let few = pieces(&text, 2, false);
            assert_eq!((few.len(), split_message(&text, MAX_TEXT, false).len()), (2, 3));
            same(&few, &text);
            let (lines, sent): (Vec<&str>, Vec<&str>) = (text.lines().collect(), few.iter().flat_map(|p| p.lines()).collect());
            // (An empty line at the end of a message is not to be seen there.)
            assert!(sent.iter().all(|l| lines.contains(l)) && lines.len() - sent.len() < few.len(), "{:?}", few.iter().map(|p| p.lines().next()).collect::<Vec<_>>());
        }
        // Code in Markdown keeps its closed blocks.
        let code = format!("{}\n\n```\n{}\n```", "mở đầu ".repeat(280).trim(), list.trim());
        assert_eq!(pieces(&code, 2, true), split_message(&code, MAX_TEXT, false));
        assert_eq!((pieces("hi", 0, false), pieces("hi", 4, true)), (vec!["hi".to_string()], vec!["hi".to_string()]));
    }

    #[test]
    fn names() {
        assert!(download_name("https://x/a/b.jpg?x", "", "").ends_with(".jpg"));
        assert_eq!(download_name("https://x/dl", "../../etc/passwd", ""), "passwd.bin");
        assert_eq!(download_name("https://x/dl", "pic", "image/png"), "pic.png");
        assert_eq!(download_name("https://x/dl", "文件（1）.jpg", ""), "文件（1）.jpg");
        assert!(download_name("https://x/dl", "", "application/pdf").starts_with("qq_file_"));
        assert!(is_image_name("x.svg") && !is_image_name("x.pdf"));
    }

    /// Whatever breaks off leaves nothing behind that looks like the file.
    #[tokio::test]
    async fn only_a_whole_download_is_kept() {
        use punibot_core::{config::Config, db::DbStore, state::AppState};
        use tokio::io::AsyncReadExt;
        // Stands in for QQ's file server (as a proxy, so nothing goes online).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for sent in [1000, 3000] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.read(&mut [0u8; 4096]).await;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/zip\r\ncontent-length: 3000\r\nconnection: close\r\n\r\n").await;
                let _ = sock.write_all(&vec![7u8; sent]).await;
                let _ = sock.shutdown().await;
            }
        });
        let root = std::env::temp_dir().join(format!("punibot-qq-download-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let folder = root.join("media");
        let cfg = Config::default();
        let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
        let section = json!({ "appId": "1", "secret": "s", "mediaDir": folder.to_string_lossy() });
        let ctx = ChannelContext::new(state, "qq", section.as_object().unwrap().clone(), &cfg);
        let settings = Settings::from_ctx(&ctx).unwrap();
        let mut qq = QQ::new(ctx, settings);
        qq.raw = reqwest::Client::builder().proxy(reqwest::Proxy::http(&proxy).unwrap()).build().unwrap();
        let kept = || std::fs::read_dir(&folder).unwrap().flatten().map(|f| f.path()).collect::<Vec<_>>();

        assert!(qq.download("http://93.184.216.34/report.zip", "report.zip").await.is_err());
        assert_eq!(kept(), Vec::<PathBuf>::new());
        let whole = qq.download("http://93.184.216.34/report.zip", "report.zip").await.unwrap();
        assert!(whole.to_string_lossy().ends_with("_report.zip") && std::fs::metadata(&whole).unwrap().len() == 3000);
        assert_eq!(kept(), [whole]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn gateway_protocol() {
        let mut s = Session::default();
        let id = s.login("tok", INTENTS);
        assert_eq!(id["op"], 2);
        assert_eq!(id["d"]["token"], "QQBot tok");
        assert_eq!(id["d"]["intents"], INTENTS);
        s.id = Some("sess".into());
        s.seq = Some(9);
        assert_eq!(s.login("tok", INTENTS), json!({ "op": 6, "d": { "token": "QQBot tok", "session_id": "sess", "seq": 9 } }));
        assert_eq!(close_action(4004), CloseAction::Identify(true));
        assert_eq!(close_action(4009), CloseAction::Identify(false));
        assert!(matches!(close_action(4914), CloseAction::Fatal(_)));
        assert!(matches!(close_action(4014), CloseAction::Fatal(_)));
        assert_eq!(close_action(1006), CloseAction::Resume);
    }

    #[test]
    fn secret_decrypts() {
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
        let key = [3u8; 32];
        let nonce = [9u8; 12];
        let sealing = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).unwrap());
        let mut buf = b"s3cret".to_vec();
        sealing.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut buf).unwrap();
        let blob = base64::engine::general_purpose::STANDARD.encode([nonce.to_vec(), buf].concat());
        assert_eq!(decrypt_secret(&blob, &key).unwrap(), "s3cret");
        assert!(decrypt_secret(&blob, &[4u8; 32]).is_err());
        assert!(decrypt_secret("AAAA", &key).is_err());
        assert_eq!(id_string(Some(&json!(1020))), "1020");
    }
}
