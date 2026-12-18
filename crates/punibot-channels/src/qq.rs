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
//! Hidden settings (for tests): `tokenUrl`, `apiBase`, `gatewayUrl`,
//! `portalBase`, `intents`.

use crate::ws;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, Login, LoginStep, Outbound, SendError, Stop, Target};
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
}

pub struct QQ {
    ctx: ChannelContext,
    cfg: Settings,
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// Passive replies to one message need distinct sequence numbers.
    seq: AtomicU64,
    seen: Mutex<VecDeque<String>>,
    /// The bot's user id (from READY), to strip its mentions.
    me: Mutex<Option<String>>,
    raw: reqwest::Client,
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
        Self { ctx, cfg, token: Default::default(), seq: AtomicU64::new(1), seen: Mutex::default(), me: Mutex::default(), raw }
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
        let token = self.token().await?;
        let mut req = self
            .ctx
            .http
            .request(method, format!("{}{path}", self.cfg.api))
            .header("Authorization", format!("QQBot {token}"))
            .header("X-Union-Appid", &self.cfg.app_id)
            .timeout(Duration::from_secs(60));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 401 {
            // The token expired early: get a new one and retry.
            *self.token.lock().await = None;
            return Err(SendError::retry(format!("QQ HTTP 401 {}", api_error(&v))));
        }
        if !(200..300).contains(&status) {
            return Err(SendError::from_status(status, format!("QQ HTTP {status} {}", api_error(&v))));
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
        tokio::spawn(self.clone().on_message(kind, d));
    }

    async fn on_message(self: Arc<Self>, kind: Kind, d: Value) {
        let me = self.me.lock().unwrap().clone();
        let Some(r) = parse_event(kind, &d, me.as_deref()) else { return };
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
            if let Err(e) = self.post_text(&target, &self.cfg.ack, Some(&r.id)).await {
                eprintln!("qq: acknowledgement failed: {e}");
            }
        }
        let msg = Inbound { sender_id: r.user, chat_id: r.chat_id, text, media, is_dm: dm, meta, authorized: Some(true), ..Default::default() };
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
        match result.and(tokio::fs::rename(&part, &target).await.map_err(|e| e.to_string())) {
            Ok(()) => Ok(target),
            Err(e) => {
                let _ = tokio::fs::remove_file(&part).await;
                Err(e)
            }
        }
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

    async fn post_text(&self, target: &Target, text: &str, msg_id: Option<&str>) -> Result<(), SendError> {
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
        self.api(Method::POST, &Self::messages_path(kind, target), Some(body)).await.map(|_| ())
    }

    /// Upload a file (base64) and send it as a rich media message.
    async fn send_media(&self, target: &Target, path: &Path, msg_id: Option<&str>) -> Result<(), SendError> {
        let kind = Kind::of(target);
        if !matches!(kind, Kind::C2c | Kind::Group) {
            return Err(SendError::fatal("attachments are only supported in C2C and group chats"));
        }
        let data = std::fs::read(path).map_err(|e| SendError::fatal(format!("cannot read {}: {e}", path.display())))?;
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
        self.api(Method::POST, &Self::messages_path(kind, target), Some(msg)).await.map(|_| ())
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
        // Passive reply to the user's message; proactive sends have none.
        let msg_id = msg.target.meta_str("msg_id").filter(|_| !msg.proactive);
        for p in &msg.media {
            if let Err(e) = self.send_media(&msg.target, p, msg_id).await {
                if e.retryable {
                    return Err(e);
                }
                eprintln!("qq: media send failed for {}: {e}", p.display());
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
                self.post_text(&msg.target, &format!("[Attachment send failed: {name}]"), msg_id).await?;
            }
        }
        let mut text = msg.text.trim().to_string();
        for row in &msg.buttons {
            text.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        for part in split_message(text.trim(), MAX_TEXT, false) {
            self.post_text(&msg.target, &part, msg_id).await?;
        }
        Ok(())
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
        text = if text.is_empty() { format!("[Reply to: {q}]") } else { format!("[Reply to: {q}]\n{text}") };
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
    fn names() {
        assert!(download_name("https://x/a/b.jpg?x", "", "").ends_with(".jpg"));
        assert_eq!(download_name("https://x/dl", "../../etc/passwd", ""), "passwd.bin");
        assert_eq!(download_name("https://x/dl", "pic", "image/png"), "pic.png");
        assert_eq!(download_name("https://x/dl", "文件（1）.jpg", ""), "文件（1）.jpg");
        assert!(download_name("https://x/dl", "", "application/pdf").starts_with("qq_file_"));
        assert!(is_image_name("x.svg") && !is_image_name("x.pdf"));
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
