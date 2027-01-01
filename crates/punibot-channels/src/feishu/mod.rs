//! Feishu / Lark: the long connection (a WebSocket carrying protobuf frames,
//! see `frame.rs`) brings events in, the Open API (tenant access token)
//! sends replies, files, reactions and CardKit streaming cards.
//! Ported from nanobot's `channels/feishu/` (runtime.py, websocket.py,
//! config.py, connect.py), which uses the `lark_oapi` SDK.
//!
//! - DMs (`p2p`) go through `allowFrom` + pairing; groups follow
//!   `groupPolicy` (`mention`: only messages that @mention the bot).
//! - `topicIsolation`: each group thread (root message) is its own session. A
//!   command beside them (`/stop`, also as an answer to a message of PUNI) goes
//!   to the one it is about (`util::beside`).
//! - `replyToMessage`: answers quote the user's message (in groups: in a
//!   thread); messages inside a thread always stay in it.
//! - `streaming`: answers stream into a CardKit card.
//!
//! Hidden settings (for tests): `apiBase`, `accountsBase` (login).

pub mod frame;
mod api;
mod format;
mod login;
use crate::ws;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::split_message;
use punibot_core::channels::{
    async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, Login, OutKind, Outbound, SendError, Stop, Target,
};
use punibot_core::say;
use reqwest::Method;
use serde_json::{json, Map, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::util::{self, beside::{about_a_topic, Beside}};
use api::Api;
use format::{Format, Mention};
use frame::{Frame, METHOD_CONTROL, METHOD_DATA};

const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;
/// What Feishu takes (its documentation, December 2026).
const MAX_FILE_BYTES: u64 = 30 * 1024 * 1024;
const MAX_PICTURE_BYTES: u64 = 10 * 1024 * 1024;
/// A group is asked for the names of its members again after this time.
const NAMES_AGAIN: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_PING: Duration = Duration::from_secs(120);
const SEEN_LIMIT: usize = 1000;
/// So many of PUNI's loose messages in groups are remembered, with what they were about.
const LOOSE_MAX: usize = 500;
/// Characters of Markdown per card (a card body may be at most 30 KB).
const CARD_TEXT_MAX_LEN: usize = 6000;
/// Pieces of a card sent as plain text when the card is refused.
const FALLBACK_TEXT_LEN: usize = 3500;
const REPLY_CONTEXT_MAX_LEN: usize = 200;
const STREAM_ELEMENT: &str = "streaming_md";
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp", "ico", "tiff", "tif"];

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "feishu"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(Feishu::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        let api = Api::new(ctx.http.clone(), &cfg.api, &cfg.app_id, &cfg.app_secret);
        api.tenant_token().await.map_err(|e| {
            if e.retryable { format!("Could not reach Feishu now, try again later ({e}).") } else { format!("Feishu rejected the app credentials: {e}") }
        })?;
        let bot = fetch_bot(&api).await.map_err(|e| format!("The app credentials work, but the bot info could not be read (is the bot capability on?): {e}"))?;
        Ok(format!("Feishu bot {}", bot.name))
    }

    fn supports_login(&self) -> bool {
        true
    }

    async fn login(&self, ctx: &ChannelContext, login: Login) -> Result<Map<String, Value>, String> {
        login::login(ctx, login).await
    }
}

/// The `channels.feishu` settings.
#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    app_id: String,
    app_secret: String,
    api: String,
    encrypt_key: String,
    react_emoji: String,
    done_emoji: String,
    tool_hint_prefix: String,
    /// `mention` (default) or `open`.
    group_policy: String,
    reply_to_message: bool,
    streaming: bool,
    topic_isolation: bool,
}

/// A string setting that may be set to "" on purpose (to turn a feature off).
fn str_setting(ctx: &ChannelContext, key: &str, default: &str) -> String {
    if ctx.value(key).is_some_and(|v| !v.is_null()) { ctx.str(key) } else { default.to_string() }
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let lark = ctx.str("domain").eq_ignore_ascii_case("lark");
        let s = Self {
            app_id: ctx.str("appId"),
            app_secret: ctx.str("appSecret"),
            api: ctx.str_or("apiBase", if lark { api::LARK_BASE } else { api::FEISHU_BASE }).trim_end_matches('/').to_string(),
            encrypt_key: ctx.str("encryptKey"),
            react_emoji: str_setting(ctx, "reactEmoji", "THUMBSUP"),
            done_emoji: str_setting(ctx, "doneEmoji", ""),
            tool_hint_prefix: str_setting(ctx, "toolHintPrefix", "🔧"),
            group_policy: ctx.str_or("groupPolicy", "mention").to_ascii_lowercase(),
            reply_to_message: ctx.bool("replyToMessage", false),
            streaming: ctx.bool("streaming", true),
            topic_isolation: ctx.bool("topicIsolation", true),
        };
        if s.app_id.is_empty() || s.app_secret.is_empty() {
            return Err("Feishu needs the App ID and App Secret (or sign in with the QR code).".into());
        }
        Ok(s)
    }
}

// ---------------------------------------------------------------------------
// Inbound rules (pure, unit tested)

/// The fields of an `im.message.receive_v1` event a user wrote.
#[derive(Debug, Clone, Default)]
pub(crate) struct Incoming {
    message_id: String,
    sender_id: String,
    chat_id: String,
    chat_type: String,
    msg_type: String,
    /// `message.content` as written (a JSON string).
    raw: String,
    content: Value,
    mentions: Vec<Mention>,
    parent_id: Option<String>,
    root_id: Option<String>,
    thread_id: Option<String>,
}

impl Incoming {
    fn is_dm(&self) -> bool {
        self.chat_type == "p2p"
    }
}

/// A user message from an event payload; `None` for other events, bot
/// messages and events missing routing fields.
pub(crate) fn parse_message(event: &Value) -> Option<Incoming> {
    if event.pointer("/header/event_type").and_then(Value::as_str) != Some("im.message.receive_v1") {
        return None;
    }
    let ev = event.get("event")?;
    let message = ev.get("message")?;
    let sender = ev.get("sender")?;
    if sender.get("sender_type").and_then(Value::as_str) == Some("bot") {
        return None;
    }
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_string);
    let raw = s(message, "content").unwrap_or_default();
    Some(Incoming {
        message_id: s(message, "message_id")?,
        sender_id: sender.pointer("/sender_id/open_id").and_then(Value::as_str).filter(|x| !x.is_empty())?.to_string(),
        chat_id: s(message, "chat_id")?,
        chat_type: s(message, "chat_type")?,
        msg_type: s(message, "message_type")?,
        content: serde_json::from_str::<Value>(&raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({})),
        raw,
        mentions: format::parse_mentions(message),
        parent_id: s(message, "parent_id"),
        root_id: s(message, "root_id"),
        thread_id: s(message, "thread_id"),
    })
}

/// `groupPolicy`: whether a group message is for the bot.
pub(crate) fn group_message_for_bot(cfg: &Settings, m: &Incoming, bot_open_id: Option<&str>) -> bool {
    cfg.group_policy == "open" || format::is_bot_mentioned(&m.raw, &m.mentions, bot_open_id)
}

/// Group threads are separate sessions with `topicIsolation`; DMs and
/// whole groups use the default `<channel>:<chat_id>`.
pub(crate) fn session_key(cfg: &Settings, channel: &str, m: &Incoming) -> Option<String> {
    (!m.is_dm() && cfg.topic_isolation).then(|| format!("{channel}:{}:{}", m.chat_id, m.root_id.as_deref().unwrap_or(&m.message_id)))
}

fn is_group(t: &Target) -> bool {
    t.meta_str("chat_type").unwrap_or("group") != "p2p"
}

/// Replies in groups open a thread only with `replyToMessage`.
fn reply_in_thread(cfg: &Settings, t: &Target) -> bool {
    is_group(t) && cfg.reply_to_message
}

/// The message to reply to for tool hints and streaming cards: in groups,
/// when the message is in a thread or `replyToMessage` is on.
fn thread_reply_target(cfg: &Settings, t: &Target) -> Option<String> {
    let id = t.meta_str("message_id")?;
    (is_group(t) && (t.meta_str("thread_id").is_some() || cfg.reply_to_message)).then(|| id.to_string())
}

/// How the messages of one send are delivered.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReplyPlan {
    /// Reply to this message (else create a message in the chat).
    reply_to: Option<String>,
    /// Inside a thread every message replies (so it stays in the thread);
    /// otherwise only the first one quotes the user.
    every: bool,
    in_thread: bool,
    first: bool,
}

pub(crate) fn reply_plan(cfg: &Settings, t: &Target, kind: OutKind, proactive: bool) -> ReplyPlan {
    let msg_id = t.meta_str("message_id").map(str::to_string);
    let threaded = t.meta_str("thread_id").is_some();
    let reply_to = if threaded || (cfg.reply_to_message && kind != OutKind::Progress && !proactive) { msg_id } else { None };
    ReplyPlan { reply_to, every: threaded, in_thread: reply_in_thread(cfg, t), first: true }
}

fn receive_id_type(chat_id: &str) -> &'static str {
    if chat_id.starts_with("oc_") { "chat_id" } else { "open_id" }
}

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

/// Decrypt an `{"encrypt": "…"}` event: AES-256-CBC, key = SHA-256 of the
/// encrypt key, IV = the first 16 bytes, PKCS#7 padding.
pub(crate) fn decrypt_event(encrypt_key: &str, data: &str) -> Option<Value> {
    use aes::cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit};
    let key = ring::digest::digest(&ring::digest::SHA256, encrypt_key.as_bytes());
    let raw = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
    if raw.len() < 32 || raw.len() % 16 != 0 {
        return None;
    }
    let (iv, body) = raw.split_at(16);
    let cipher = aes::Aes256::new(GenericArray::from_slice(key.as_ref()));
    let mut prev = iv;
    let mut out = Vec::with_capacity(body.len());
    for chunk in body.chunks(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        out.extend(block.iter().zip(prev).map(|(a, b)| a ^ b));
        prev = chunk;
    }
    let pad = *out.last()? as usize;
    if pad == 0 || pad > 16 || out[out.len() - pad..].iter().any(|&b| b as usize != pad) {
        return None;
    }
    out.truncate(out.len() - pad);
    serde_json::from_slice(&out).ok()
}

// ---------------------------------------------------------------------------
// The driver

#[derive(Clone, Default)]
struct Bot {
    open_id: String,
    name: String,
}

async fn fetch_bot(api: &Api) -> Result<Bot, SendError> {
    let v = api.call(Method::GET, "/open-apis/bot/v3/info", None).await?;
    let bot = v.get("bot").or_else(|| v.pointer("/data/bot")).cloned().unwrap_or(Value::Null);
    let s = |k: &str| bot.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Ok(Bot { open_id: s("open_id"), name: Some(s("app_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "bot".into()) })
}

/// A streaming card being filled.
#[derive(Default)]
struct Stream {
    card_id: Option<String>,
    /// The chat message showing the card.
    message_id: Option<String>,
    /// CardKit operations need a strictly increasing sequence.
    sequence: i64,
    /// Streaming failed: the final text is sent as a message.
    dead: bool,
}

pub struct Feishu {
    ctx: ChannelContext,
    cfg: Settings,
    api: Api,
    bot: Mutex<Bot>,
    seen: Mutex<(HashSet<String>, VecDeque<String>)>,
    /// Messages accepted since their turn started (they get the reaction).
    fresh: Mutex<HashSet<String>>,
    /// What PUNI has said lately beside the topics of a group: the message, and the
    /// session it came from. Whoever answers one with a command means that work.
    loose: Mutex<VecDeque<(String, String)>>,
    /// Reactions to remove when the turn ends, per session: (message, reaction).
    reactions: Mutex<HashMap<String, Vec<(String, String)>>>,
    /// Streaming cards by `chat_id \n stream_id`.
    streams: Mutex<HashMap<String, Stream>>,
    /// DM chats that just got the "new session" divider (the `/new` reply is skipped).
    new_session: Mutex<HashSet<String>>,
    /// Names of people in groups, by open id, and when a group was asked for them.
    names: Mutex<HashMap<String, String>>,
    asked: tokio::sync::Mutex<HashMap<String, Instant>>,
    chats: util::InOrder,
}

enum End {
    Stopped,
    Fatal(String),
    Retry(String),
}

fn ping_interval(conf: &Value) -> Option<Duration> {
    conf.get("PingInterval").and_then(Value::as_u64).filter(|&s| s > 0).map(|s| Duration::from_secs(s.clamp(5, 600)))
}

fn service_id(url: &str) -> i32 {
    reqwest::Url::parse(url).ok().and_then(|u| u.query_pairs().find(|(k, _)| k == "service_id").and_then(|(_, v)| v.parse().ok())).unwrap_or(0)
}

impl Feishu {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        let api = Api::new(ctx.http.clone(), &cfg.api, &cfg.app_id, &cfg.app_secret);
        Self {
            ctx,
            cfg,
            api,
            bot: Mutex::new(Bot::default()),
            seen: Mutex::new((HashSet::new(), VecDeque::new())),
            fresh: Mutex::new(HashSet::new()),
            loose: Mutex::new(VecDeque::new()),
            reactions: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            new_session: Mutex::new(HashSet::new()),
            names: Mutex::default(),
            asked: Default::default(),
            chats: Default::default(),
        }
    }

    fn bot_open_id(&self) -> Option<String> {
        Some(self.bot.lock().unwrap().open_id.clone()).filter(|id| !id.is_empty())
    }

    /// First time for this message id? (Feishu may deliver an event twice.)
    fn first_time(&self, id: &str) -> bool {
        let mut seen = self.seen.lock().unwrap();
        if !seen.0.insert(id.to_string()) {
            return false;
        }
        seen.1.push_back(id.to_string());
        if seen.1.len() > SEEN_LIMIT {
            if let Some(old) = seen.1.pop_front() {
                seen.0.remove(&old);
            }
        }
        true
    }

    // -- Long connection --------------------------------------------------

    /// One long connection, from the endpoint request to close.
    async fn session(self: &Arc<Self>, stop: &mut Stop, connected: &mut bool) -> End {
        let (url, conf) = match self.api.ws_endpoint().await {
            Ok(v) => v,
            Err(e) if !e.retryable => return End::Fatal(format!("{e}. Check the App ID/Secret and that the app uses the long connection for events.")),
            Err(e) => return End::Retry(e.message),
        };
        let mut ping_every = ping_interval(&conf).unwrap_or(DEFAULT_PING);
        let service = service_id(&url);
        let proxy = self.ctx.proxy_url();
        let mut socket = tokio::select! {
            r = ws::connect(&url, proxy.as_deref(), CONNECT_TIMEOUT) => match r {
                Ok(s) => s,
                Err(e) => return End::Retry(format!("cannot open the Feishu long connection: {e}")),
            },
            _ = stop.wait() => return End::Stopped,
        };
        *connected = true;
        let name = self.bot.lock().unwrap().name.clone();
        self.ctx.set_connected(Some(format!("Feishu bot {}", if name.is_empty() { "connected" } else { &name })));
        let mut parts = frame::Parts::default();
        let mut next_ping = Instant::now();
        let mut last_rx = Instant::now();
        loop {
            tokio::select! {
                _ = stop.wait() => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                    return End::Stopped;
                }
                _ = tokio::time::sleep_until(next_ping) => {
                    if last_rx.elapsed() > ping_every * 2 + Duration::from_secs(30) {
                        return End::Retry("no data from Feishu for too long".into());
                    }
                    if let Err(e) = socket.send(Message::Binary(Frame::ping(service).encode().into())).await {
                        return End::Retry(format!("Feishu connection failed: {e}"));
                    }
                    next_ping = Instant::now() + ping_every;
                }
                msg = socket.next() => {
                    last_rx = Instant::now();
                    let data = match msg {
                        None | Some(Ok(Message::Close(_))) => return End::Retry("Feishu closed the connection".into()),
                        Some(Err(e)) => return End::Retry(format!("Feishu connection failed: {e}")),
                        Some(Ok(Message::Binary(b))) => b,
                        Some(Ok(_)) => continue,
                    };
                    let Ok(f) = Frame::decode(&data) else { continue };
                    if f.method == METHOD_CONTROL {
                        // A pong may carry a new client config.
                        if f.header("type") == Some("pong") {
                            let conf = f.payload.as_deref().and_then(|p| serde_json::from_slice::<Value>(p).ok());
                            if let Some(i) = conf.as_ref().and_then(ping_interval) {
                                ping_every = i;
                            }
                        }
                        continue;
                    }
                    if f.method != METHOD_DATA {
                        continue;
                    }
                    let started = std::time::Instant::now();
                    let num = |k: &str, d: usize| f.header(k).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(d);
                    let (sum, seq) = (num("sum", 1), num("seq", 0));
                    let id = f.header("message_id").unwrap_or("").to_string();
                    let Some(payload) = parts.add(&id, sum, seq, f.payload.clone().unwrap_or_default()) else { continue };
                    if f.header("type") == Some("event") {
                        match self.parse_event(&payload) {
                            Some(ev) => self.dispatch(&ev),
                            None => eprintln!("feishu: unreadable event payload"),
                        }
                    }
                    // Acknowledge, or Feishu delivers the event again.
                    let ack = f.ack(started.elapsed().as_millis());
                    if let Err(e) = socket.send(Message::Binary(ack.encode().into())).await {
                        return End::Retry(format!("Feishu connection failed: {e}"));
                    }
                }
            }
        }
    }

    fn parse_event(&self, payload: &[u8]) -> Option<Value> {
        let v: Value = serde_json::from_slice(payload).ok()?;
        match v.get("encrypt").and_then(Value::as_str) {
            Some(data) if !self.cfg.encrypt_key.is_empty() => decrypt_event(&self.cfg.encrypt_key, data),
            Some(_) => None,
            None => Some(v),
        }
    }

    // -- Inbound ----------------------------------------------------------

    async fn deliver(self: &Arc<Self>, msg: Inbound) {
        let me: Arc<dyn Channel> = self.clone();
        self.ctx.receive(me, msg).await;
    }

    /// Each conversation gets its messages in the order they come in.
    fn dispatch(self: &Arc<Self>, event: &Value) {
        let Some(m) = parse_message(event) else { return };
        let text = m.content.get("text").and_then(Value::as_str).unwrap_or("");
        let words = format::strip_leading_bot_mention(text, &m.mentions, self.bot_open_id().as_deref());
        let chat = session_key(&self.cfg, &self.ctx.name, &m).unwrap_or_else(|| m.chat_id.clone());
        self.chats.run(&chat, &words, |place| self.clone().on_message(m, place));
    }

    async fn on_message(self: Arc<Self>, m: Incoming, place: util::Place) {
        let bot = self.bot_open_id();
        if !m.is_dm() && !group_message_for_bot(&self.cfg, &m, bot.as_deref()) {
            return;
        }
        if !self.first_time(&m.message_id) {
            return;
        }
        // Unknown senders: a pairing code in DMs, silence in groups.
        if !self.ctx.is_allowed(&m.sender_id) {
            if m.is_dm() {
                let meta = json!({ "chat_type": "p2p" });
                let msg = Inbound { sender_id: m.sender_id.clone(), chat_id: m.sender_id.clone(), is_dm: true, authorized: Some(false), meta, ..Default::default() };
                self.deliver(msg).await;
            }
            return;
        }

        let mut parts: Vec<String> = Vec::new();
        let mut media: Vec<PathBuf> = Vec::new();
        let c = &m.content;
        let cs = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match m.msg_type.as_str() {
            "text" => {
                let text = cs("text");
                if !text.is_empty() {
                    let text = format::strip_leading_bot_mention(&text, &m.mentions, bot.as_deref());
                    parts.push(format::resolve_mentions(&text, &m.mentions));
                }
            }
            "post" => {
                let (text, images) = format::post_content(c);
                if !text.is_empty() {
                    parts.push(text);
                }
                for key in images {
                    let (path, marker) = self.download(&m.message_id, "image", &key, None).await;
                    media.extend(path);
                    parts.push(marker);
                }
                let (files, folders) = format::post_files(c);
                for f in folders {
                    parts.push(format!("[folder: {f} — folder attachments cannot be downloaded; ask the user to send a zip archive]"));
                }
                for f in files {
                    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    let (path, marker) = self.download(&m.message_id, "file", &s("file_key"), Some(&s("file_name"))).await;
                    media.extend(path);
                    parts.push(marker);
                }
            }
            kind @ ("image" | "audio" | "file" | "media") => {
                let key = if kind == "image" { cs("image_key") } else { cs("file_key") };
                if key.is_empty() {
                    parts.push(format!("[{kind}: missing file key]"));
                } else {
                    let (path, marker) = self.download(&m.message_id, kind, &key, Some(&cs("file_name"))).await;
                    // Voice messages are transcribed by core.
                    if path.is_none() || kind != "audio" {
                        parts.push(marker);
                    }
                    media.extend(path);
                }
            }
            "share_chat" | "share_user" | "interactive" | "share_calendar_event" | "system" | "merge_forward" => {
                parts.push(format::share_text(c, &m.msg_type));
            }
            other => parts.push(format!("[{other}]")),
        }
        if let Some(parent) = &m.parent_id {
            if let Some(ctx) = self.reply_context(parent).await {
                // A command is one only at the beginning, and `/stop` needs nothing behind it.
                match parts.first().map(|p| p.trim()).filter(|p| p.starts_with('/')) {
                    None => parts.insert(0, ctx),
                    Some(command) if command.contains(char::is_whitespace) => parts.push(ctx),
                    Some(_) => {}
                }
            }
        }
        let content = parts.join("\n");
        if content.trim().is_empty() && media.is_empty() {
            return;
        }
        let session = session_key(&self.cfg, &self.ctx.name, &m);
        let chat_id = if m.is_dm() { m.sender_id.clone() } else { m.chat_id.clone() };
        let react_key = session.clone().unwrap_or_else(|| format!("{}:{chat_id}", self.ctx.name));
        let meta = json!({
            "message_id": m.message_id, "chat_type": m.chat_type, "msg_type": m.msg_type, "sender_id": m.sender_id,
            "parent_id": m.parent_id, "root_id": m.root_id, "thread_id": m.thread_id, "react_key": react_key,
        });
        let mut msg = Inbound {
            sender_id: m.sender_id.clone(),
            sender_name: None,
            chat_id,
            text: content,
            media,
            is_dm: m.is_dm(),
            authorization_id: None,
            session_key: session,
            meta,
            authorized: Some(true),
        };
        // (What waits in its own topic comes first: the work beside it is another matter.)
        if util::calls_off(&self.ctx, &*self, &msg, &place).await || self.command_beside(&m, &msg.text, &msg.meta).await {
            return;
        }
        if !m.is_dm() {
            msg.sender_name = self.name_of(&m.chat_id, &m.sender_id).await;
        }
        if !place.goes_on() {
            return;
        }
        if m.is_dm() && msg.text.trim().eq_ignore_ascii_case("/new") {
            // A "New session started." divider in the chat replaces the command reply.
            let divider = json!({ "type": "divider", "params": { "divider_text": { "text": "New session started." } } });
            match self.create(&m.sender_id, "system", divider.to_string()).await {
                Ok(_) => {
                    self.new_session.lock().unwrap().insert(m.sender_id.clone());
                }
                Err(e) => eprintln!("feishu: new-session divider failed: {e}"),
            }
        }
        self.fresh.lock().unwrap().insert(m.message_id.clone());
        self.deliver(msg).await;
    }

    /// Does what a command says that was written at the top of a group (`beside`), or
    /// as an answer to a message that began no talk: PUNI's own steps and answers
    /// stand loose in the group, and whoever answers one means the work it is about.
    /// The reply stands beside it; where the topic has its own answers sent stays as
    /// it was. False: this is a message like any other.
    async fn command_beside(&self, m: &Incoming, text: &str, meta: &Value) -> bool {
        let Some(command) = about_a_topic(text) else { return false };
        let Some(own) = session_key(&self.cfg, &self.ctx.name, m) else { return false };
        let bot = Some(self.bot.lock().unwrap().name.clone()).filter(|b| !b.is_empty()).unwrap_or_else(|| "PUNI".into());
        let choose = say!(
            "To choose one, reply to the message that asked for it with: @{bot} {command}",
            "Muốn chọn việc nào, bạn trả lời (reply) đúng tin đã giao việc đó với nội dung: @{bot} {command}"
        );
        let beside = Beside {
            command,
            text,
            who: &m.sender_id,
            group: format!("{}:{}", self.ctx.name, m.chat_id),
            own,
            pointed: m.root_id.as_deref().and_then(|root| self.is_about(root)),
            below: m.root_id.is_some(),
            names: self.names.lock().unwrap().clone(),
            choose,
        };
        beside.run(&self.ctx, self, Target { chat_id: m.chat_id.clone(), meta: meta.clone() }).await
    }

    /// What the others in a group call somebody. The events carry only his id;
    /// the list of members has the names, where the app may read it.
    async fn name_of(&self, chat_id: &str, user: &str) -> Option<String> {
        let known = || self.names.lock().unwrap().get(user).cloned();
        if let Some(name) = known() {
            return Some(name);
        }
        // (Two who write at once: the second waits for the list of the first.)
        let mut asked = self.asked.lock().await;
        if known().is_none() && asked.get(chat_id).is_none_or(|at| at.elapsed() >= NAMES_AGAIN) {
            asked.insert(chat_id.to_string(), Instant::now());
            // A message does not wait long for a name.
            let _ = tokio::time::timeout(Duration::from_secs(5), self.read_members(chat_id)).await;
        }
        known()
    }

    async fn read_members(&self, chat_id: &str) {
        let mut next = String::new();
        for _ in 0..10 {
            let path = format!("/open-apis/im/v1/chats/{}/members?member_id_type=open_id&page_size=100{next}", enc(chat_id));
            let list = match self.api.call(Method::GET, &path, None).await {
                Ok(v) => v["data"].clone(),
                Err(e) => return eprintln!("feishu: the names in {chat_id} cannot be read: {e}"),
            };
            for m in list["items"].as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (m["member_id"].as_str(), m["name"].as_str()) {
                    self.names.lock().unwrap().insert(id.to_string(), name.to_string());
                }
            }
            match list["page_token"].as_str() {
                Some(t) if list["has_more"] == true && !t.is_empty() => next = format!("&page_token={}", enc(t)),
                _ => return,
            }
        }
    }

    /// `[Reply to: …]` with the text of the quoted message.
    async fn reply_context(&self, message_id: &str) -> Option<String> {
        let v = self.api.call(Method::GET, &format!("/open-apis/im/v1/messages/{}", enc(message_id)), None).await.ok()?;
        let item = v.pointer("/data/items/0")?;
        let content: Value = serde_json::from_str(item.pointer("/body/content")?.as_str()?).ok()?;
        let text = match item.get("msg_type").and_then(Value::as_str)? {
            "text" => content.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string(),
            "post" => format::post_content(&content).0.trim().to_string(),
            _ => String::new(),
        };
        if text.is_empty() {
            return None;
        }
        let short = if text.chars().count() > REPLY_CONTEXT_MAX_LEN { text.chars().take(REPLY_CONTEXT_MAX_LEN).collect::<String>() + "..." } else { text };
        Some(format!("[Reply to: {short}]"))
    }

    /// Download a message resource into the media folder; returns the path
    /// and a marker for the prompt.
    async fn download(&self, message_id: &str, kind: &str, key: &str, name: Option<&str>) -> (Option<PathBuf>, String) {
        // The resource API knows only `image` and `file` (audio and video are files).
        let res_type = if kind == "image" { "image" } else { "file" };
        let path = format!("/open-apis/im/v1/messages/{}/resources/{}?type={res_type}", enc(message_id), enc(key));
        let (data, header_name) = match self.api.download(&path, MAX_DOWNLOAD_BYTES).await {
            Ok(r) if !r.0.is_empty() => r,
            Ok(_) => return (None, format!("[{kind}: download failed]")),
            Err(e) => {
                eprintln!("feishu: {kind} {key} not downloaded: {e}");
                return (None, format!("[{kind}: download failed]"));
            }
        };
        let short: String = key.chars().take(16).collect();
        let fallback = if kind == "image" { format!("{short}.jpg") } else { short };
        let given = header_name.or_else(|| name.filter(|n| !n.is_empty()).map(str::to_string)).unwrap_or(fallback);
        // Only the last path component: names come from the sender.
        let mut file = given.rsplit(['/', '\\']).next().unwrap_or("").to_string();
        if file.is_empty() || file == "." || file == ".." {
            file = format!("{kind}.bin");
        }
        // Voice messages are opus in OGG: name them so transcription accepts them.
        if kind == "audio" && ![".opus", ".ogg", ".oga"].iter().any(|e| file.to_ascii_lowercase().ends_with(e)) {
            file.push_str(".ogg");
        }
        match util::save_bytes(&self.ctx.media_dir(), &file, &data) {
            Ok(p) => (Some(p), format!("[{kind}: {file}]")),
            Err(e) => {
                eprintln!("feishu: {e}");
                (None, format!("[{kind}: download failed]"))
            }
        }
    }

    // -- Outbound ---------------------------------------------------------

    /// The conversation a message of PUNI was about that stands loose in a group.
    fn is_about(&self, message_id: &str) -> Option<String> {
        self.loose.lock().unwrap().iter().find(|(id, _)| id == message_id).map(|(_, session)| session.clone())
    }

    /// Post a new message in a chat (`oc_…` group or `ou_…` user).
    async fn create(&self, chat_id: &str, msg_type: &str, content: String) -> Result<String, SendError> {
        let path = format!("/open-apis/im/v1/messages?receive_id_type={}", receive_id_type(chat_id));
        let v = self.api.call(Method::POST, &path, Some(json!({ "receive_id": chat_id, "msg_type": msg_type, "content": content }))).await?;
        Ok(v.pointer("/data/message_id").and_then(Value::as_str).unwrap_or("").to_string())
    }

    async fn reply(&self, message_id: &str, msg_type: &str, content: &str, in_thread: bool) -> Result<String, SendError> {
        let mut body = json!({ "msg_type": msg_type, "content": content });
        if in_thread {
            body["reply_in_thread"] = json!(true);
        }
        let v = self.api.call(Method::POST, &format!("/open-apis/im/v1/messages/{}/reply", enc(message_id)), Some(body)).await?;
        Ok(v.pointer("/data/message_id").and_then(Value::as_str).unwrap_or("").to_string())
    }

    /// Send one message following the plan; a failed reply falls back to a
    /// new message.
    async fn post(&self, t: &Target, plan: &mut ReplyPlan, msg_type: &str, content: String) -> Result<String, SendError> {
        if let Some(id) = plan.reply_to.clone() {
            if plan.every || plan.first {
                plan.first = false;
                match self.reply(&id, msg_type, &content, plan.in_thread).await {
                    Ok(m) => return Ok(m),
                    Err(e) => eprintln!("feishu: reply to {id} failed ({e}); sending a new message"),
                }
            }
        }
        let id = self.create(&t.chat_id, msg_type, content).await?;
        if is_group(t) {
            let mut loose = self.loose.lock().unwrap();
            loose.push_back((id.clone(), Self::react_key(t)));
            if loose.len() > LOOSE_MAX {
                loose.pop_front();
            }
        }
        Ok(id)
    }

    /// Send a card; when Feishu refuses it, send `text` as plain text.
    async fn post_card(&self, t: &Target, plan: &mut ReplyPlan, card: Value, text: &str, parts: &mut util::Parts<'_>) -> Result<(), SendError> {
        let card = card.to_string();
        loop {
            match self.post(t, plan, "interactive", card.clone()).await {
                Err(e) if !e.retryable => {
                    eprintln!("feishu: card refused ({e}); sending text instead");
                    break;
                }
                sent => {
                    if !parts.piece(text, sent.map(|_| ())).await? {
                        return Ok(());
                    }
                }
            }
        }
        for piece in split_message(text, FALLBACK_TEXT_LEN, false) {
            self.post_piece(t, plan, "text", json!({ "text": piece }), &piece, parts).await?;
        }
        Ok(())
    }

    /// One piece of a text, which is tried again by itself when others are there.
    async fn post_piece(&self, t: &Target, plan: &mut ReplyPlan, msg_type: &str, content: Value, text: &str, parts: &mut util::Parts<'_>) -> Result<(), SendError> {
        let content = content.to_string();
        while parts.piece(text, self.post(t, plan, msg_type, content.clone()).await.map(|_| ())).await? {}
        Ok(())
    }

    /// Send text as `text`, `post` or cards, whichever renders it.
    async fn send_text(&self, t: &Target, plan: &mut ReplyPlan, text: &str, kind: OutKind, parts: &mut util::Parts<'_>) -> Result<(), SendError> {
        // Pairing must not depend on rich-text or card permissions.
        let fmt = if kind == OutKind::Pairing { Format::Text } else { format::detect_format(text) };
        match fmt {
            Format::Text => self.post_piece(t, plan, "text", json!({ "text": text.trim() }), text, parts).await,
            Format::Post => self.post_piece(t, plan, "post", format::markdown_to_post(text), text, parts).await,
            Format::Card => {
                for piece in split_message(text, CARD_TEXT_MAX_LEN, false) {
                    for group in format::split_by_tables(format::card_elements(&piece), 1) {
                        self.post_card(t, plan, format::card(group), &piece, parts).await?;
                    }
                }
                Ok(())
            }
        }
    }

    async fn send_file(&self, t: &Target, plan: &mut ReplyPlan, path: &Path) -> Result<(), SendError> {
        let (msg_type, content) = self.upload(path).await?;
        self.post(t, plan, msg_type, content.to_string()).await.map(|_| ())
    }

    async fn upload(&self, path: &Path) -> Result<(&'static str, Value), SendError> {
        let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        let part = || util::file_part(path).map_err(SendError::fatal);
        let picture = IMAGE_EXTS.contains(&ext.as_str());
        let meta = std::fs::metadata(path).map_err(|e| SendError::fatal(format!("cannot be read: {e}")))?;
        let (most, place) = if picture { (MAX_PICTURE_BYTES, "Feishu (for a picture)") } else { (MAX_FILE_BYTES, "Feishu") };
        if !meta.is_file() {
            return Err(SendError::fatal("it is not a file"));
        } else if meta.len() == 0 {
            return Err(SendError::fatal("it is empty, and Feishu takes no empty files"));
        } else if meta.len() > most {
            return Err(SendError::fatal(too_large(most, place)));
        }
        if picture {
            let url = self.api.url("/open-apis/im/v1/images");
            let v = self
                .api
                .send("image upload", api::UPLOAD_TIMEOUT, |token| {
                    let form = reqwest::multipart::Form::new().text("image_type", "message").part("image", part()?);
                    Ok(self.api.http.post(&url).bearer_auth(token).multipart(form))
                })
                .await?;
            let key = v.pointer("/data/image_key").and_then(Value::as_str).unwrap_or("");
            return Ok(("image", json!({ "image_key": key })));
        }
        let file_type = match ext.as_str() {
            "opus" => "opus",
            "mp4" => "mp4",
            "pdf" => "pdf",
            "doc" | "docx" => "doc",
            "xls" | "xlsx" => "xls",
            "ppt" | "pptx" => "ppt",
            _ => "stream",
        };
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let url = self.api.url("/open-apis/im/v1/files");
        let v = self
            .api
            .send("file upload", api::UPLOAD_TIMEOUT, |token| {
                let form = reqwest::multipart::Form::new().text("file_type", file_type).text("file_name", name.clone()).part("file", part()?);
                Ok(self.api.http.post(&url).bearer_auth(token).multipart(form))
            })
            .await?;
        let key = v.pointer("/data/file_key").and_then(Value::as_str).unwrap_or("");
        // Feishu plays audio and video inline only with these message types.
        let msg_type = match ext.as_str() {
            "opus" => "audio",
            "mp4" | "mov" | "avi" => "media",
            _ => "file",
        };
        Ok((msg_type, json!({ "file_key": key })))
    }

    // -- Streaming (CardKit) ------------------------------------------------

    async fn card_text(&self, card_id: &str, text: &str, sequence: i64) -> bool {
        let path = format!("/open-apis/cardkit/v1/cards/{}/elements/{STREAM_ELEMENT}/content", enc(card_id));
        let body = json!({ "content": text, "sequence": sequence, "uuid": uuid::Uuid::new_v4().to_string() });
        match self.api.call(Method::PUT, &path, Some(body)).await {
            Ok(_) => true,
            Err(e) => {
                eprintln!("feishu: streaming card update failed: {e}");
                false
            }
        }
    }

    async fn card_streaming(&self, card_id: &str, enabled: bool, sequence: i64) -> bool {
        let path = format!("/open-apis/cardkit/v1/cards/{}/settings", enc(card_id));
        let settings = json!({ "config": { "streaming_mode": enabled } }).to_string();
        let body = json!({ "settings": settings, "sequence": sequence, "uuid": uuid::Uuid::new_v4().to_string() });
        self.api.call(Method::PATCH, &path, Some(body)).await.is_ok()
    }

    /// Update the card text; when Feishu closed streaming (it times out),
    /// turn it on again and retry. Returns success and the last sequence used.
    async fn card_text_reopen(&self, card_id: &str, text: &str, mut sequence: i64) -> (bool, i64) {
        if self.card_text(card_id, text, sequence).await {
            return (true, sequence);
        }
        sequence += 1;
        if !self.card_streaming(card_id, true, sequence).await {
            return (false, sequence);
        }
        sequence += 1;
        (self.card_text(card_id, text, sequence).await, sequence)
    }

    /// Create a streaming card and post it in the chat.
    async fn open_card(&self, t: &Target, st: &mut Stream) -> Result<String, SendError> {
        let card = json!({
            "schema": "2.0",
            "config": { "wide_screen_mode": true, "update_multi": true, "streaming_mode": true },
            "body": { "elements": [{ "tag": "markdown", "content": "", "element_id": STREAM_ELEMENT }] },
        });
        let v = self.api.call(Method::POST, "/open-apis/cardkit/v1/cards", Some(json!({ "type": "card_json", "data": card.to_string() }))).await?;
        let card_id = v.pointer("/data/card_id").and_then(Value::as_str).filter(|c| !c.is_empty()).ok_or_else(|| SendError::fatal("Feishu gave no card id"))?.to_string();
        let mut plan = ReplyPlan { reply_to: thread_reply_target(&self.cfg, t), every: true, in_thread: reply_in_thread(&self.cfg, t), first: true };
        let content = json!({ "type": "card", "data": { "card_id": card_id } }).to_string();
        st.message_id = Some(self.post(t, &mut plan, "interactive", content).await?).filter(|m| !m.is_empty());
        st.card_id = Some(card_id.clone());
        Ok(card_id)
    }

    async fn stream_step(&self, t: &Target, st: &mut Stream, text: &str) -> Result<(), SendError> {
        if st.dead {
            return Ok(());
        }
        match st.card_id.clone() {
            None => {
                let card = match self.open_card(t, st).await {
                    Ok(c) => c,
                    Err(e) => {
                        st.dead = true;
                        return Err(e);
                    }
                };
                let (ok, seq) = self.card_text_reopen(&card, text, 1).await;
                st.sequence = seq;
                if !ok {
                    // Do not leave an empty card behind.
                    st.dead = true;
                    st.sequence += 1;
                    self.card_streaming(&card, false, st.sequence).await;
                    if let Some(id) = st.message_id.take() {
                        let _ = self.api.call(Method::DELETE, &format!("/open-apis/im/v1/messages/{}", enc(&id)), None).await;
                    }
                    return Err(SendError::fatal("Feishu streaming card could not be filled"));
                }
            }
            Some(card) => {
                let (ok, seq) = self.card_text_reopen(&card, text, st.sequence + 1).await;
                st.sequence = seq;
                if !ok {
                    st.sequence += 1;
                    self.card_streaming(&card, false, st.sequence).await;
                    st.dead = true;
                }
            }
        }
        Ok(())
    }

    /// The final text: last card update and streaming off, or (when the
    /// card failed) a regular message.
    async fn stream_finish(&self, t: &Target, mut st: Stream, text: &str) -> Result<(), SendError> {
        if let (Some(card), false) = (st.card_id.clone(), st.dead) {
            let (ok, seq) = self.card_text_reopen(&card, text, st.sequence + 1).await;
            st.sequence = seq + 1;
            // Streaming off ends the "generating" preview in the chat list.
            let closed = self.card_streaming(&card, false, st.sequence).await;
            if ok {
                if !closed {
                    self.card_streaming(&card, false, st.sequence + 1).await;
                }
                return Ok(());
            }
            eprintln!("feishu: streaming card {card} final update failed; sending the answer as a message");
        }
        let mut plan = ReplyPlan { reply_to: thread_reply_target(&self.cfg, t), every: true, in_thread: reply_in_thread(&self.cfg, t), first: true };
        self.send_text(t, &mut plan, text, OutKind::Answer, &mut util::Parts::new()).await
    }

    fn react_key(t: &Target) -> String {
        t.meta_str("react_key").unwrap_or(&t.chat_id).to_string()
    }

    async fn add_reaction(&self, message_id: &str, emoji: &str) -> Option<String> {
        let path = format!("/open-apis/im/v1/messages/{}/reactions", enc(message_id));
        match self.api.call(Method::POST, &path, Some(json!({ "reaction_type": { "emoji_type": emoji } }))).await {
            Ok(v) => v.pointer("/data/reaction_id").and_then(Value::as_str).map(str::to_string),
            Err(e) => {
                eprintln!("feishu: reaction failed: {e}");
                None
            }
        }
    }
}

#[async_trait]
impl Channel for Feishu {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut failures = 0u32;
        loop {
            match self.api.tenant_token().await {
                Ok(_) => break,
                Err(e) if !e.retryable => return Err(format!("Feishu rejected the app credentials: {e}")),
                Err(e) => {
                    self.ctx.set_reconnecting(&e.message);
                    if !stop.sleep(util::backoff(failures)).await {
                        return Ok(());
                    }
                    failures += 1;
                }
            }
        }
        // Who the bot is: needed to recognise @mentions (best effort, as nanobot).
        match fetch_bot(&self.api).await {
            Ok(b) => *self.bot.lock().unwrap() = b,
            Err(e) => eprintln!("feishu: bot info unavailable ({e}); @mention matching may be inaccurate"),
        }
        failures = 0;
        loop {
            let mut connected = false;
            let end = self.session(&mut stop, &mut connected).await;
            if connected {
                failures = 0;
            }
            match end {
                End::Stopped => return Ok(()),
                End::Fatal(e) => return Err(e),
                End::Retry(error) => {
                    eprintln!("feishu: {error}; reconnecting");
                    self.ctx.set_reconnecting(&error);
                    let wait = util::backoff(failures);
                    failures += 1;
                    if !stop.sleep(wait).await {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let t = &msg.target;
        let p2p = !is_group(t);
        // After `/new` in a DM the divider already told the user.
        if msg.kind == OutKind::Command && p2p && msg.media.is_empty() && msg.buttons.is_empty() && self.new_session.lock().unwrap().remove(&t.chat_id) {
            return Ok(());
        }
        if msg.kind == OutKind::ToolHint {
            let hint = msg.text.trim();
            if hint.is_empty() {
                return Ok(());
            }
            let text = format::format_tool_hint(hint, &self.cfg.tool_hint_prefix);
            let card = format::card(vec![json!({ "tag": "markdown", "content": text })]);
            let mut plan = ReplyPlan { reply_to: thread_reply_target(&self.cfg, t), every: true, in_thread: reply_in_thread(&self.cfg, t), first: true };
            return self.post_card(t, &mut plan, card, &text, &mut util::Parts::new()).await;
        }
        let mut plan = reply_plan(&self.cfg, t, msg.kind, msg.proactive);
        let mut parts = util::Parts::new();
        for path in &msg.media {
            while parts.file(path, self.send_file(t, &mut plan, path).await).await {}
        }
        let mut text = msg.text.trim().to_string();
        if !msg.buttons.is_empty() {
            let rows: Vec<String> = msg.buttons.iter().map(|row| row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")).collect();
            text = format!("{text}\n\n{}", rows.join("\n")).trim().to_string();
        }
        if !text.is_empty() {
            self.send_text(t, &mut plan, &text, msg.kind, &mut parts).await?;
        }
        parts.end()
    }

    /// Whoever answers in a group begins a chat of its own with that, and brings
    /// along what he answers (`reply_context`).
    async fn chat_of(&self, to: &str, _buttons: bool) -> Option<String> {
        (!self.cfg.topic_isolation || receive_id_type(to) != "chat_id").then(|| to.to_string())
    }

    fn streaming(&self) -> bool {
        self.cfg.streaming
    }

    fn stream_interval(&self) -> Duration {
        Duration::from_millis(500)
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let key = format!("{}\n{stream_id}", target.chat_id);
        let mut st = self.streams.lock().unwrap().remove(&key).unwrap_or_default();
        if done {
            return self.stream_finish(target, st, text).await;
        }
        let r = self.stream_step(target, &mut st, text).await;
        self.streams.lock().unwrap().insert(key, st);
        r
    }

    async fn stream_discard(&self, target: &Target, stream_id: &str) {
        let st = self.streams.lock().unwrap().remove(&format!("{}\n{stream_id}", target.chat_id));
        if let Some(id) = st.and_then(|s| s.message_id) {
            if let Err(e) = self.api.call(Method::DELETE, &format!("/open-apis/im/v1/messages/{}", enc(&id)), None).await {
                eprintln!("feishu: could not delete the discarded card: {e}");
            }
        }
    }

    async fn turn_started(&self, target: &Target) {
        let Some(id) = target.meta_str("message_id") else { return };
        if !self.fresh.lock().unwrap().remove(id) || self.cfg.react_emoji.is_empty() {
            return;
        }
        if let Some(rid) = self.add_reaction(id, &self.cfg.react_emoji).await {
            self.reactions.lock().unwrap().entry(Self::react_key(target)).or_default().push((id.to_string(), rid));
        }
    }

    async fn turn_finished(&self, target: &Target) {
        let Some(list) = self.reactions.lock().unwrap().remove(&Self::react_key(target)) else { return };
        for (mid, rid) in &list {
            let path = format!("/open-apis/im/v1/messages/{}/reactions/{}", enc(mid), enc(rid));
            if let Err(e) = self.api.call(Method::DELETE, &path, None).await {
                eprintln!("feishu: could not remove the reaction: {e}");
            }
        }
        if let (false, Some(id)) = (self.cfg.done_emoji.is_empty(), target.meta_str("message_id")) {
            self.add_reaction(id, &self.cfg.done_emoji).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Settings {
        Settings { group_policy: "mention".into(), streaming: true, topic_isolation: true, react_emoji: "THUMBSUP".into(), ..Default::default() }
    }

    fn event(chat_type: &str, text: &str, mentions: Value) -> Value {
        json!({
            "schema": "2.0",
            "header": { "event_id": "e1", "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_alice", "user_id": "u1" }, "sender_type": "user" },
                "message": {
                    "message_id": "om_1", "chat_id": "oc_group", "chat_type": chat_type, "message_type": "text",
                    "content": json!({ "text": text }).to_string(), "mentions": mentions,
                }
            }
        })
    }

    #[test]
    fn events_are_parsed() {
        let m = parse_message(&event("p2p", "hi", json!([]))).unwrap();
        assert_eq!((m.message_id.as_str(), m.sender_id.as_str(), m.chat_type.as_str(), m.msg_type.as_str()), ("om_1", "ou_alice", "p2p", "text"));
        assert_eq!(m.content["text"], "hi");
        assert!(m.is_dm() && m.parent_id.is_none());
        let mut bot = event("p2p", "hi", json!([]));
        bot["event"]["sender"]["sender_type"] = json!("bot");
        assert!(parse_message(&bot).is_none());
        let mut other = event("p2p", "hi", json!([]));
        other["header"]["event_type"] = json!("im.message.reaction.created_v1");
        assert!(parse_message(&other).is_none());
        let mut missing = event("p2p", "hi", json!([]));
        missing["event"]["message"]["chat_id"] = json!("");
        assert!(parse_message(&missing).is_none());
    }

    #[test]
    fn group_policy() {
        let mut c = cfg();
        let plain = parse_message(&event("group", "just chatting", json!([]))).unwrap();
        let ment = json!([{ "key": "@_user_1", "name": "punibot", "id": { "open_id": "ou_bot" } }]);
        let mentioned = parse_message(&event("group", "@_user_1 hi", ment)).unwrap();
        assert!(!group_message_for_bot(&c, &plain, Some("ou_bot")));
        assert!(group_message_for_bot(&c, &mentioned, Some("ou_bot")));
        assert!(!group_message_for_bot(&c, &mentioned, Some("ou_other")));
        assert!(group_message_for_bot(&c, &parse_message(&event("group", "@_all hi", json!([]))).unwrap(), Some("ou_bot")));
        c.group_policy = "open".into();
        assert!(group_message_for_bot(&c, &plain, Some("ou_bot")));
    }

    #[test]
    fn session_keys() {
        let mut c = cfg();
        let mut m = parse_message(&event("group", "x", json!([]))).unwrap();
        assert_eq!(session_key(&c, "feishu", &m), Some("feishu:oc_group:om_1".into()));
        m.root_id = Some("om_root".into());
        assert_eq!(session_key(&c, "feishu", &m), Some("feishu:oc_group:om_root".into()));
        c.topic_isolation = false;
        assert_eq!(session_key(&c, "feishu", &m), None);
        let dm = parse_message(&event("p2p", "x", json!([]))).unwrap();
        assert_eq!(session_key(&cfg(), "feishu", &dm), None);
    }

    fn target(meta: Value) -> Target {
        Target { chat_id: "oc_group".into(), meta }
    }

    #[test]
    fn reply_plans() {
        let mut c = cfg();
        let group = target(json!({ "message_id": "om_1", "chat_type": "group" }));
        assert_eq!(reply_plan(&c, &group, OutKind::Answer, false).reply_to, None);
        c.reply_to_message = true;
        let p = reply_plan(&c, &group, OutKind::Answer, false);
        assert_eq!((p.reply_to.as_deref(), p.every, p.in_thread), (Some("om_1"), false, true));
        assert_eq!(reply_plan(&c, &group, OutKind::Progress, false).reply_to, None);
        assert_eq!(reply_plan(&c, &group, OutKind::Answer, true).reply_to, None);
        let dm = target(json!({ "message_id": "om_1", "chat_type": "p2p" }));
        assert!(!reply_plan(&c, &dm, OutKind::Answer, false).in_thread);
        assert_eq!(thread_reply_target(&c, &dm), None);
        c.reply_to_message = false;
        let topic = target(json!({ "message_id": "om_2", "chat_type": "group", "thread_id": "omt_1" }));
        let p = reply_plan(&c, &topic, OutKind::Progress, true);
        assert_eq!((p.reply_to.as_deref(), p.every, p.in_thread), (Some("om_2"), true, false));
        assert_eq!(thread_reply_target(&c, &topic), Some("om_2".into()));
        assert_eq!(thread_reply_target(&c, &group), None);
    }

    #[test]
    fn ids_and_config_helpers() {
        assert_eq!(receive_id_type("oc_123"), "chat_id");
        assert_eq!(receive_id_type("ou_123"), "open_id");
        assert_eq!(service_id("wss://x.feishu.cn/ws/v2?fpid=1&device_id=d&service_id=33"), 33);
        assert_eq!(service_id("not a url"), 0);
        assert_eq!(ping_interval(&json!({ "PingInterval": 90 })), Some(Duration::from_secs(90)));
        assert_eq!(ping_interval(&json!({ "PingInterval": 1 })), Some(Duration::from_secs(5)));
        assert_eq!(ping_interval(&Value::Null), None);
    }

    #[test]
    fn encrypted_events_are_decrypted() {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let plain = br#"{"header":{"event_type":"im.message.receive_v1"}}"#;
        let key = ring::digest::digest(&ring::digest::SHA256, b"secret-key");
        let cipher = aes::Aes256::new(GenericArray::from_slice(key.as_ref()));
        let mut data = plain.to_vec();
        let pad = 16 - data.len() % 16;
        data.extend(std::iter::repeat_n(pad as u8, pad));
        let iv = [7u8; 16];
        let mut out = iv.to_vec();
        let mut prev = iv.to_vec();
        for chunk in data.chunks(16) {
            let mut block = GenericArray::clone_from_slice(&chunk.iter().zip(&prev).map(|(a, b)| a ^ b).collect::<Vec<u8>>());
            cipher.encrypt_block(&mut block);
            prev = block.to_vec();
            out.extend_from_slice(&block);
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(out);
        assert_eq!(decrypt_event("secret-key", &b64).unwrap()["header"]["event_type"], "im.message.receive_v1");
        assert!(decrypt_event("wrong-key", &b64).is_none());
        assert!(decrypt_event("secret-key", "bm90IGVub3VnaA==").is_none());
    }
}
