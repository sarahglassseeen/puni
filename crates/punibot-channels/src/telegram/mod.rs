//! Telegram: Bot API long polling (or a webhook), Markdown answers as
//! Telegram HTML, streaming by editing one message, inline keyboards,
//! reactions and the typing indicator.
//!
//! Config (`channels.telegram`): `token`, `allowFrom` (user ids or
//! usernames; group ids for `groupPolicy: allowlist`), `groupPolicy`
//! (`mention` | `open` | `allowlist`), `mode` (`polling` | `webhook` with
//! `webhookUrl`, `webhookSecretToken`, `webhookListenHost`/`Port`,
//! `webhookPath`, `webhookMaxConnections`), `replyToMessage`, `reactEmoji`,
//! `streaming`, `streamEditInterval`, `inlineKeyboards`, `useProxy`, and
//! the hidden `apiBase` (default `https://api.telegram.org`).

mod api;
pub mod format;

use crate::util;
use api::{Api, ApiError};
use format::Chunk;
use punibot_core::channels::{
    async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop, Target,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

const DEFAULT_API: &str = "https://api.telegram.org";
/// Bot API download limit.
const MAX_DOWNLOAD: u64 = 20 * 1024 * 1024;
/// Bot API upload limits (photos above 10 MB go as documents).
const MAX_UPLOAD: u64 = 50 * 1024 * 1024;
const MAX_PHOTO: u64 = 10 * 1024 * 1024;
const POLL_TIMEOUT_SECS: u64 = 25;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The same for a text that goes once more, because no answer came the first time.
const TEXT_AGAIN: Duration = Duration::from_secs(60);
const REPLY_CONTEXT_MAX: usize = 4000;
/// A per-chat inbound worker exits after this long without updates.
const WORKER_IDLE: Duration = Duration::from_secs(60);
/// Photos sent as an album arrive as separate updates this close together.
const ALBUM_WAIT: Duration = Duration::from_millis(600);

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(Telegram::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let token = ctx.str("token");
        if token.is_empty() {
            return Err("Set the bot token from @BotFather.".into());
        }
        let shape = regex::Regex::new(r"^\d+:[A-Za-z0-9_-]{20,}$").expect("valid regex");
        if !shape.is_match(&token) {
            return Err("This is not a bot token: Telegram tokens look like 123456:ABC… (from @BotFather).".into());
        }
        let api = Api::new(ctx.http.clone(), &ctx.str_or("apiBase", DEFAULT_API), &token);
        match api.call("getMe", &json!({}), Duration::from_secs(15)).await {
            Ok(me) => Ok(format!("bot @{}", bot_name(&me))),
            Err(e) if e.code == 0 => Err(format!("Could not reach Telegram: {e}")),
            Err(e) if e.bad_token() || e.code == 400 || e.code == 403 => Err(format!("Telegram rejected the bot token: {e}")),
            Err(e) => Err(format!("Telegram could not verify the token: {e}")),
        }
    }
}

fn bot_name(me: &Value) -> String {
    str_at(me, "/username").or_else(|| str_at(me, "/first_name")).unwrap_or("bot").to_string()
}

// ---------------------------------------------------------------------------
// Settings

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupPolicy {
    /// Answer allowed senders when the bot is mentioned or replied to.
    Mention,
    /// Answer every message of allowed senders.
    Open,
    /// Answer every message in groups listed in `allowFrom`, and of allowed
    /// senders anywhere.
    Allowlist,
}

struct Webhook {
    url: String,
    host: String,
    port: u16,
    path: String,
    secret: String,
    max_connections: i64,
}

struct Settings {
    token: String,
    api_base: String,
    webhook: Option<Webhook>,
    policy: GroupPolicy,
    reply_to: bool,
    react: String,
    streaming: bool,
    interval: Duration,
    keyboards: bool,
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let token = ctx.str("token");
        if token.is_empty() {
            return Err("Telegram bot token is missing (get one from @BotFather).".into());
        }
        let policy = match ctx.str("groupPolicy").to_ascii_lowercase().as_str() {
            "open" => GroupPolicy::Open,
            "allowlist" => GroupPolicy::Allowlist,
            _ => GroupPolicy::Mention,
        };
        let webhook = if ctx.str("mode").eq_ignore_ascii_case("webhook") {
            let url = ctx.str("webhookUrl");
            if !url.starts_with("https://") || url.len() <= "https://".len() {
                return Err("Telegram webhook mode needs a public HTTPS webhookUrl.".into());
            }
            let secret = ctx.str("webhookSecretToken");
            if secret.is_empty() || secret.len() > 256 || !secret.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return Err("Telegram webhook mode needs webhookSecretToken: 1-256 characters from A-Z, a-z, 0-9, _ and -.".into());
            }
            let path = ctx.str_or("webhookPath", "/telegram");
            if !path.starts_with('/') {
                return Err("webhookPath must start with \"/\".".into());
            }
            Some(Webhook {
                url,
                host: ctx.str_or("webhookListenHost", "127.0.0.1"),
                port: u16::try_from(ctx.int("webhookListenPort", 8081)).ok().filter(|p| *p > 0).ok_or("webhookListenPort must be 1-65535")?,
                path,
                secret,
                max_connections: ctx.int("webhookMaxConnections", 4).clamp(1, 100),
            })
        } else {
            None
        };
        Ok(Self {
            token,
            api_base: ctx.str_or("apiBase", DEFAULT_API),
            webhook,
            policy,
            reply_to: ctx.bool("replyToMessage", false),
            react: match ctx.value("reactEmoji") {
                None => "👀".into(),
                Some(_) => ctx.str("reactEmoji"),
            },
            streaming: ctx.bool("streaming", true),
            interval: Duration::from_secs_f64(ctx.float("streamEditInterval", 0.6).clamp(0.1, 60.0)),
            keyboards: ctx.bool("inlineKeyboards", false),
        })
    }
}

// ---------------------------------------------------------------------------
// Inbound decisions (pure, unit-tested)

#[derive(Debug, Clone, Default)]
pub struct Bot {
    pub id: i64,
    pub username: String,
}

/// What to do with an incoming message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Ignore,
    /// Hand it to the agent; core checks this id against `allowFrom`.
    Accept(String),
    /// An unknown sender in a private chat: core replies with a pairing code.
    Pair,
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn i64_at(v: &Value, ptr: &str) -> Option<i64> {
    v.pointer(ptr).and_then(Value::as_i64)
}

fn id_at(v: &Value, ptr: &str) -> Option<String> {
    i64_at(v, ptr).map(|i| i.to_string())
}

/// The allowFrom entry that admits `user`: its id (also when approved by
/// pairing), its username (with or without `@`), or the legacy `id|username`.
/// An entry of his own comes before a `*` that lets him in as well: core asks
/// for it when he wants to approve somebody.
fn sender_auth(user: &Value, allow: &[String], allowed: &dyn Fn(&str) -> bool) -> Option<String> {
    let id = id_at(user, "/id")?;
    let by_name = str_at(user, "/username")
        .and_then(|name| allow.iter().find(|a| a.trim_start_matches('@').eq_ignore_ascii_case(name) || **a == format!("{id}|{name}")));
    if by_name.is_none() && !allowed(&id) {
        return None;
    }
    Some(by_name.cloned().unwrap_or(id))
}

const KNOWN_COMMANDS: &[&str] = &["/start", "/help", "/new", "/reset", "/stop", "/goal", "/cancel_goal", "/pairing"];

/// `Some(true)`: a command for this bot; `Some(false)`: for another bot
/// (`/stop@other_bot`); `None`: not a command we know.
fn command_target(text: &str, bot: &Bot) -> Option<bool> {
    let head = text.split_whitespace().next().filter(|h| h.starts_with('/'))?;
    match head.split_once('@') {
        Some((_, who)) => Some(!bot.username.is_empty() && who.eq_ignore_ascii_case(&bot.username)),
        None => KNOWN_COMMANDS.contains(&head.to_ascii_lowercase().as_str()).then_some(true),
    }
}

/// UTF-16 slice (Telegram entity offsets count UTF-16 units).
fn utf16_slice(text: &str, offset: usize, len: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    units.get(offset..offset.saturating_add(len)).map(String::from_utf16_lossy).unwrap_or_default()
}

/// Whether the bot is @mentioned in the text or caption.
fn mentions_bot(msg: &Value, bot: &Bot) -> bool {
    if bot.username.is_empty() && bot.id == 0 {
        return false;
    }
    let handle = format!("@{}", bot.username).to_lowercase();
    [("text", "entities"), ("caption", "caption_entities")].iter().any(|(tk, ek)| {
        let text = msg.get(*tk).and_then(Value::as_str).unwrap_or("");
        let by_entity = msg.get(*ek).and_then(Value::as_array).into_iter().flatten().any(|e| {
            match e.get("type").and_then(Value::as_str) {
                Some("text_mention") => i64_at(e, "/user/id") == Some(bot.id),
                Some("mention") => {
                    let (Some(off), Some(len)) = (i64_at(e, "/offset"), i64_at(e, "/length")) else { return false };
                    !bot.username.is_empty() && utf16_slice(text, off.max(0) as usize, len.max(0) as usize).to_lowercase() == handle
                }
                _ => false,
            }
        });
        by_entity || (!bot.username.is_empty() && text.to_lowercase().contains(&handle))
    })
}

fn replies_to_bot(msg: &Value, bot: &Bot) -> bool {
    bot.id != 0 && i64_at(msg, "/reply_to_message/from/id") == Some(bot.id)
}

/// Decide whether a message is for the agent. Private chats are DMs. In
/// groups only allowed senders count (`allowlist` also admits listed
/// groups as a whole), `mention` needs an @mention or a reply to the bot,
/// and commands addressed to another bot are ignored.
pub fn gate(msg: &Value, bot: &Bot, policy: GroupPolicy, allow: &[String], allowed: &dyn Fn(&str) -> bool) -> Gate {
    let Some(user) = msg.get("from") else { return Gate::Ignore };
    if user.get("is_bot").and_then(Value::as_bool) == Some(true) || (bot.id != 0 && i64_at(user, "/id") == Some(bot.id)) {
        return Gate::Ignore;
    }
    let text = str_at(msg, "/text").or_else(|| str_at(msg, "/caption")).unwrap_or("");
    let auth = sender_auth(user, allow, allowed);
    if str_at(msg, "/chat/type") == Some("private") {
        return match auth {
            Some(a) => Gate::Accept(a),
            None if id_at(user, "/id").is_some() => Gate::Pair,
            None => Gate::Ignore,
        };
    }
    let command = command_target(text, bot);
    if command == Some(false) {
        return Gate::Ignore;
    }
    if policy == GroupPolicy::Allowlist {
        if let Some(chat) = id_at(msg, "/chat/id").filter(|c| allow.contains(c)) {
            return Gate::Accept(chat);
        }
    }
    let Some(auth) = auth else { return Gate::Ignore };
    if policy != GroupPolicy::Mention || command == Some(true) || mentions_bot(msg, bot) || replies_to_bot(msg, bot) {
        Gate::Accept(auth)
    } else {
        Gate::Ignore
    }
}

/// The forum topic (or private-chat thread) of a message.
pub fn thread_of(msg: &Value) -> Option<i64> {
    let tid = i64_at(msg, "/message_thread_id")?;
    let topical = msg.get("is_topic_message").and_then(Value::as_bool) == Some(true)
        || msg.pointer("/chat/is_forum").and_then(Value::as_bool) == Some(true)
        || str_at(msg, "/chat/type") == Some("private");
    topical.then_some(tid)
}

/// Session key: one per chat, or per forum topic.
pub fn session_key_of(msg: &Value) -> Option<String> {
    let chat = id_at(msg, "/chat/id")?;
    Some(match thread_of(msg) {
        Some(t) => format!("telegram:{chat}:topic:{t}"),
        None => format!("telegram:{chat}"),
    })
}

/// `[Reply to …: text]` for a message that replies to another one.
pub fn reply_context(msg: &Value, bot: &Bot) -> Option<String> {
    let r = msg.get("reply_to_message")?;
    if r.get("forum_topic_created").is_some() {
        return None; // every topic message "replies" to the topic's first message
    }
    let text = str_at(r, "/text").or_else(|| str_at(r, "/caption"))?;
    let text = if text.chars().count() > REPLY_CONTEXT_MAX {
        format!("{}...", text.chars().take(REPLY_CONTEXT_MAX).collect::<String>())
    } else {
        text.to_string()
    };
    Some(if bot.id != 0 && i64_at(r, "/from/id") == Some(bot.id) {
        format!("[Reply to bot: {text}]")
    } else if let Some(u) = str_at(r, "/from/username") {
        format!("[Reply to @{u}: {text}]")
    } else if let Some(n) = str_at(r, "/from/first_name") {
        format!("[Reply to {n}: {text}]")
    } else {
        format!("[Reply to: {text}]")
    })
}

/// Remove `@botname` from group messages.
pub fn strip_mention(text: &str, bot: &Bot) -> String {
    if bot.username.is_empty() {
        return text.trim().to_string();
    }
    match regex::Regex::new(&format!(r"(?i)@{}\b ?", regex::escape(&bot.username))) {
        Ok(re) => re.replace_all(text, "").trim().to_string(),
        Err(_) => text.trim().to_string(),
    }
}

/// The attachment of a message: (file object, kind) with the largest photo size.
fn media_of(msg: &Value) -> Option<(&Value, &'static str)> {
    if let Some(sizes) = msg.get("photo").and_then(Value::as_array) {
        return sizes.iter().max_by_key(|p| p.get("file_size").and_then(Value::as_u64).unwrap_or(0)).map(|p| (p, "image"));
    }
    [("voice", "voice"), ("audio", "audio"), ("document", "file"), ("video", "video"), ("video_note", "video"), ("animation", "animation")]
        .iter()
        .find_map(|(k, kind)| msg.get(*k).filter(|v| v.is_object()).map(|v| (v, *kind)))
}

fn extension(kind: &str, mime: Option<&str>, file_name: Option<&str>) -> String {
    let by_mime = match mime.unwrap_or("") {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "audio/ogg" => ".ogg",
        "audio/mpeg" => ".mp3",
        "audio/mp4" => ".m4a",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/webm" => ".webm",
        "video/x-matroska" => ".mkv",
        "video/3gpp" => ".3gp",
        _ => match kind {
            "image" => ".jpg",
            "voice" => ".ogg",
            "audio" => ".mp3",
            "video" => ".mp4",
            _ => "",
        },
    };
    if !by_mime.is_empty() {
        return by_mime.to_string();
    }
    file_name.and_then(|n| Path::new(n).extension()).map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default()
}

/// Inline keyboard callback data is at most 64 bytes.
pub fn callback_data(label: &str) -> String {
    let mut end = label.len().min(64);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    label[..end].to_string()
}

fn buttons_as_text(rows: &[Vec<String>]) -> String {
    rows.iter().filter(|r| !r.is_empty()).map(|r| r.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("\n")
}

/// Which send method and field a file goes with.
fn media_method(path: &str, size: u64) -> (&'static str, &'static str) {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" if size <= MAX_PHOTO => ("sendPhoto", "photo"),
        "mp4" | "mov" | "avi" | "mkv" | "webm" | "3gp" => ("sendVideo", "video"),
        "ogg" => ("sendVoice", "voice"),
        "mp3" | "m4a" | "wav" | "aac" => ("sendAudio", "audio"),
        _ => ("sendDocument", "document"),
    }
}

/// How long a file may be on its way.
fn upload_time(size: u64) -> Duration {
    util::time_for(size).max(Duration::from_secs(300))
}

/// Chat ids are numbers, or `@channelname`.
fn chat_value(chat_id: &str) -> Value {
    chat_id.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(chat_id))
}

fn chat_key(t: &Target) -> String {
    format!("{}:{}", t.chat_id, t.meta.get("message_thread_id").and_then(Value::as_i64).unwrap_or(0))
}

fn message_id(v: &Value) -> i64 {
    i64_at(v, "/message_id").unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Driver

/// A streamed answer: the message being edited and what was already
/// finished in earlier messages.
struct Stream {
    target: Target,
    key: String,
    /// The message showing the live preview.
    message_id: Option<i64>,
    /// Every message of this stream (deleted when the stream is discarded).
    ids: Vec<i64>,
    /// Byte offset in the streamed text where the live message starts.
    base: usize,
    /// Code fence reopened at the start of the live message.
    prefix: String,
    last_preview: String,
    /// What is there of it for good.
    parts: util::Parts<'static>,
    /// Nobody knows whether its first preview is there. Another one would stand beside
    /// it for ever: the answer comes at its end.
    lost: bool,
}

pub struct Telegram {
    ctx: ChannelContext,
    cfg: Settings,
    api: Api,
    bot: Mutex<Bot>,
    streams: Mutex<HashMap<String, Stream>>,
    typing: Mutex<HashMap<String, AbortHandle>>,
    /// Messages that got the "seen" reaction, per chat key.
    reactions: Mutex<HashMap<String, Vec<(String, i64)>>>,
    /// One ordered inbound worker per chat (or topic).
    workers: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
}

impl Telegram {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        let api = Api::new(ctx.http.clone(), &cfg.api_base, &cfg.token);
        Self {
            ctx,
            cfg,
            api,
            bot: Mutex::new(Bot::default()),
            streams: Mutex::new(HashMap::new()),
            typing: Mutex::new(HashMap::new()),
            reactions: Mutex::new(HashMap::new()),
            workers: Mutex::new(HashMap::new()),
        }
    }

    fn bot(&self) -> Bot {
        self.bot.lock().unwrap().clone()
    }

    fn allowed_updates(&self) -> Value {
        if self.cfg.keyboards { json!(["message", "callback_query"]) } else { json!(["message"]) }
    }

    /// Call a method; with `retry`, timeouts, 5xx and rate limits are retried
    /// here (used once part of a message is already delivered, so the
    /// manager must not resend the whole message). Not a text that may be there
    /// (`send_text`).
    async fn call(&self, method: &str, body: &Value, retry: bool) -> Result<Value, ApiError> {
        let attempts = if retry { 3 } else { 1 };
        let mut n = 0;
        loop {
            n += 1;
            match self.api.call(method, body, CALL_TIMEOUT).await {
                Err(e) if n < attempts && e.retryable() && !(method == "sendMessage" && e.lost()) => {
                    let wait = e.retry_after.map(|s| Duration::from_secs(s.min(30))).unwrap_or(Duration::from_millis(500 << (n - 1)));
                    tokio::time::sleep(wait).await;
                }
                r => return r,
            }
        }
    }

    /// Send a text. When no answer comes nobody knows whether it is there: then it
    /// goes once more, with more time, since an answer that is lost is worse than one
    /// that stands there twice. But not a third time.
    async fn send_text(&self, body: &Value, retry: bool) -> Result<Value, ApiError> {
        match self.call("sendMessage", body, retry).await {
            Err(e) if e.lost() => self.api.call("sendMessage", body, TEXT_AGAIN).await,
            r => r,
        }
    }

    fn base_body(t: &Target, thread: bool) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("chat_id".into(), chat_value(&t.chat_id));
        if thread {
            if let Some(tid) = t.meta.get("message_thread_id").and_then(Value::as_i64) {
                m.insert("message_thread_id".into(), tid.into());
            }
        }
        m
    }

    fn reply_params(&self, t: &Target, kind: OutKind) -> Option<Value> {
        let id = t.meta.get("message_id").and_then(Value::as_i64)?;
        (self.cfg.reply_to && !matches!(kind, OutKind::Progress | OutKind::ToolHint))
            .then(|| json!({ "message_id": id, "allow_sending_without_reply": true }))
    }

    /// Send one chunk as HTML, falling back to plain text when Telegram
    /// rejects the HTML. Returns the new message id.
    async fn send_chunk(&self, t: &Target, c: &Chunk, reply: Option<&Value>, markup: Option<&Value>, retry: bool) -> Result<i64, ApiError> {
        let mut body = Self::base_body(t, true);
        if let Some(r) = reply {
            body.insert("reply_parameters".into(), r.clone());
        }
        if let Some(k) = markup {
            body.insert("reply_markup".into(), k.clone());
        }
        if let Some(html) = &c.html {
            body.insert("text".into(), html.clone().into());
            body.insert("parse_mode".into(), "HTML".into());
            match self.send_text(&Value::Object(body.clone()), retry).await {
                Ok(v) => return Ok(message_id(&v)),
                Err(e) if e.code == 400 => {
                    eprintln!("telegram: HTML rejected ({e}), sending plain text");
                    body.remove("parse_mode");
                }
                Err(e) => return Err(e),
            }
        }
        body.insert("text".into(), c.md.clone().into());
        self.send_text(&Value::Object(body), retry).await.map(|v| message_id(&v))
    }

    /// Replace the text of a message (HTML, then plain); "not modified" is fine.
    async fn edit(&self, t: &Target, id: i64, c: &Chunk) -> Result<(), ApiError> {
        let mut body = Self::base_body(t, false);
        body.insert("message_id".into(), id.into());
        if let Some(html) = &c.html {
            body.insert("text".into(), html.clone().into());
            body.insert("parse_mode".into(), "HTML".into());
            match self.call("editMessageText", &Value::Object(body.clone()), true).await {
                Ok(_) => return Ok(()),
                Err(e) if e.not_modified() => return Ok(()),
                Err(e) if e.code == 400 => {
                    body.remove("parse_mode");
                }
                Err(e) => return Err(e),
            }
        }
        body.insert("text".into(), c.md.clone().into());
        match self.call("editMessageText", &Value::Object(body), true).await {
            Err(e) if !e.not_modified() => Err(e),
            _ => Ok(()),
        }
    }

    /// Send one file. It can be tried again only where nothing has arrived: one
    /// that Telegram has got goes on its way, whether anybody still waits for the
    /// answer or not, and would come twice.
    async fn send_media(&self, t: &Target, path: &Path, reply: Option<&Value>) -> Result<(), SendError> {
        let failed = |e: ApiError| {
            if e.unanswered() {
                return util::unknown("Telegram");
            }
            SendError { message: self.api.scrub(&e.to_string()), retryable: e.retryable(), retry_after: e.retry_after.map(Duration::from_secs) }
        };
        let p = path.to_string_lossy().to_string();
        if p.starts_with("http://") || p.starts_with("https://") {
            let (method, field) = media_method(p.split(['?', '#']).next().unwrap_or(&p), 0);
            let mut body = Self::base_body(t, true);
            body.insert(field.into(), p.clone().into());
            if let Some(r) = reply {
                body.insert("reply_parameters".into(), r.clone());
            }
            return self.call(method, &Value::Object(body), false).await.map(|_| ()).map_err(failed);
        }
        let meta = std::fs::metadata(path).map_err(|e| SendError::fatal(format!("cannot be read: {e}")))?;
        let size = meta.len();
        if !meta.is_file() {
            return Err(SendError::fatal("it is not a file"));
        } else if size > MAX_UPLOAD {
            return Err(SendError::fatal(too_large(MAX_UPLOAD, "Telegram")));
        }
        let (method, field) = media_method(&p, size);
        let part = util::file_part(path).map_err(SendError::fatal)?;
        let mut form = reqwest::multipart::Form::new().text("chat_id", t.chat_id.clone()).part(field, part);
        if let Some(tid) = t.meta.get("message_thread_id").and_then(Value::as_i64) {
            form = form.text("message_thread_id", tid.to_string());
        }
        if let Some(r) = reply {
            form = form.text("reply_parameters", r.to_string());
        }
        if field == "video" {
            form = form.text("supports_streaming", "true");
        }
        self.api.call_multipart(method, form, upload_time(size)).await.map(|_| ()).map_err(failed)
    }

    // --- streaming -------------------------------------------------------

    /// Finish `md` in the stream's live message (edit) and further messages. One of
    /// them that may be there holds the others up no more than one that is. `done`: the
    /// answer ends with it.
    async fn finalize(&self, st: &mut Stream, md: &str, done: bool) -> Result<(), SendError> {
        for (i, c) in format::html_chunks(md).iter().enumerate() {
            let sent = match st.message_id {
                Some(id) if i == 0 => match self.edit(&st.target, id, c).await {
                    // (An edit can be made twice, so the next step makes it again. Behind
                    // one that never came the answer would have a hole for good.)
                    Err(e) if !done && e.lost() => return Err(e.into()),
                    r => r,
                },
                _ => match self.send_chunk(&st.target, c, None, None, true).await {
                    Ok(id) => {
                        st.ids.push(id);
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
            };
            // (Each has had its tries by now.)
            let sent = sent.map_err(|e| SendError { retryable: false, ..SendError::from(e) });
            st.parts.piece(&c.md, sent).await?;
        }
        st.message_id = None;
        Ok(())
    }

    async fn stream_step(&self, st: &mut Stream, text: &str, done: bool) -> Result<(), SendError> {
        let rest = |st: &Stream| format!("{}{}", st.prefix, text.get(st.base..).unwrap_or(""));
        if done {
            let last = rest(st);
            self.finalize(st, &last, true).await?;
            return std::mem::replace(&mut st.parts, util::Parts::new()).end();
        }
        // Finish full messages and continue in a new one.
        loop {
            let seg = rest(st);
            if format::units(&seg) <= format::MD_LEN {
                break;
            }
            let cut = format::cut_point(&seg, format::MD_LEN - 200).max(st.prefix.len() + 1);
            let cut = (cut..=seg.len()).find(|&i| seg.is_char_boundary(i)).unwrap_or(seg.len());
            let (piece, reopen) = format::close_fence(&seg[..cut]);
            self.finalize(st, &piece, false).await?;
            let base = st.base + (cut - st.prefix.len());
            // (In code only the end of the line goes: blanks mean something there.)
            let gap = punibot_core::channels::text::gap(text.get(base..).unwrap_or(""), !reopen.is_empty());
            st.base = (base + gap).min(text.len());
            st.prefix = reopen;
            st.last_preview.clear();
        }
        let preview = format::strip_markdown(&rest(st));
        if preview.trim().is_empty() || preview == st.last_preview {
            return Ok(());
        }
        match st.message_id {
            Some(id) => self.edit(&st.target, id, &Chunk { md: preview.clone(), html: None }).await?,
            None if st.lost => return Err(util::unknown("Telegram")),
            None => {
                let mut body = Self::base_body(&st.target, true);
                body.insert("text".into(), preview.clone().into());
                let sent = self.call("sendMessage", &Value::Object(body), true).await;
                st.lost = sent.as_ref().is_err_and(ApiError::lost);
                let id = message_id(&sent?);
                st.message_id = Some(id);
                st.ids.push(id);
            }
        }
        st.last_preview = preview;
        Ok(())
    }

    // --- typing and reactions ---------------------------------------------

    fn start_typing(&self, t: &Target) {
        let api = self.api.clone();
        let mut body = Self::base_body(t, true);
        body.insert("action".into(), "typing".into());
        let body = Value::Object(body);
        let task = tokio::spawn(async move {
            // Telegram shows "typing…" for 5 s; stop after 30 min regardless.
            for _ in 0..450 {
                if let Err(e) = api.call("sendChatAction", &body, Duration::from_secs(10)).await {
                    if !e.retryable() {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
        });
        if let Some(old) = self.typing.lock().unwrap().insert(chat_key(t), task.abort_handle()) {
            old.abort();
        }
    }

    fn stop_typing(&self, t: &Target) {
        if let Some(h) = self.typing.lock().unwrap().remove(&chat_key(t)) {
            h.abort();
        }
    }

    async fn set_reaction(&self, chat: &str, id: i64, emoji: &str) {
        let reaction = if emoji.is_empty() { json!([]) } else { json!([{ "type": "emoji", "emoji": emoji }]) };
        let body = json!({ "chat_id": chat_value(chat), "message_id": id, "reaction": reaction });
        let _ = self.api.call("setMessageReaction", &body, Duration::from_secs(10)).await;
    }

    async fn clear_reactions(&self, key: &str) {
        let done = self.reactions.lock().unwrap().remove(key).unwrap_or_default();
        for (chat, id) in done {
            self.set_reaction(&chat, id, "").await;
        }
    }

    // --- inbound ----------------------------------------------------------

    /// Queue an update on its chat's worker so each chat is handled in order
    /// while other chats are not held up (downloads, transcription).
    fn dispatch(self: &Arc<Self>, u: Value) {
        let msg = u.get("message").or_else(|| u.pointer("/callback_query/message"));
        let Some(key) = msg.and_then(session_key_of) else { return };
        let mut workers = self.workers.lock().unwrap();
        let u = match workers.get(&key) {
            Some(tx) => match tx.send(u) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => u,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(u);
        workers.insert(key.clone(), tx);
        tokio::spawn(self.clone().worker(key, rx));
    }

    async fn worker(self: Arc<Self>, key: String, mut rx: mpsc::UnboundedReceiver<Value>) {
        let mut next: Option<Value> = None;
        loop {
            let u = match next.take() {
                Some(u) => u,
                None => match tokio::time::timeout(WORKER_IDLE, rx.recv()).await {
                    Ok(Some(u)) => u,
                    Ok(None) => return,
                    Err(_) => {
                        // Retire under the lock so `dispatch` cannot send to us meanwhile.
                        let mut w = self.workers.lock().unwrap();
                        if rx.is_empty() {
                            w.remove(&key);
                            return;
                        }
                        continue;
                    }
                },
            };
            if let Some(cq) = u.get("callback_query") {
                self.on_callback(cq).await;
                continue;
            }
            let mut batch = vec![u];
            if let Some(group) = batch[0].pointer("/message/media_group_id").and_then(Value::as_str).map(str::to_string) {
                while let Ok(Some(more)) = tokio::time::timeout(ALBUM_WAIT, rx.recv()).await {
                    if more.pointer("/message/media_group_id").and_then(Value::as_str) == Some(group.as_str()) {
                        batch.push(more);
                    } else {
                        next = Some(more);
                        break;
                    }
                }
            }
            let msgs: Vec<Value> = batch.into_iter().filter_map(|mut u| u.get_mut("message").map(Value::take)).collect();
            if !msgs.is_empty() {
                self.on_messages(&msgs).await;
            }
        }
    }

    fn gate_for(&self, msg: &Value) -> Gate {
        let allow = self.ctx.list("allowFrom");
        gate(msg, &self.bot(), self.cfg.policy, &allow, &|id| self.ctx.is_allowed(id))
    }

    /// Download a message's attachment into the media folder. `Err` holds
    /// a note for the model ("[voice: download failed]").
    async fn download(&self, msg: &Value) -> Option<Result<PathBuf, String>> {
        let (file, kind) = media_of(msg)?;
        let failed = |why: &str| Some(Err(format!("[{kind}: {why}]")));
        if file.get("file_size").and_then(Value::as_u64).is_some_and(|s| s > MAX_DOWNLOAD) {
            return failed("larger than 20 MB, not downloaded");
        }
        let Some(file_id) = str_at(file, "/file_id") else { return failed("download failed") };
        let info = match self.call("getFile", &json!({ "file_id": file_id }), true).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("telegram: getFile failed: {e}");
                return failed("download failed");
            }
        };
        let Some(remote) = str_at(&info, "/file_path") else { return failed("download failed") };
        let original = str_at(file, "/file_name");
        let ext = extension(kind, str_at(file, "/mime_type"), original.or(Some(remote)));
        let name = match original {
            Some(n) => n.to_string(),
            None => format!("{}{ext}", str_at(file, "/file_unique_id").unwrap_or(file_id)),
        };
        match util::download(&self.ctx.http, &self.api.file_url(remote), None, &self.ctx.media_dir(), &name, MAX_DOWNLOAD).await {
            Ok(p) => Some(Ok(p)),
            Err(e) => {
                eprintln!("telegram: {}", self.api.scrub(&e));
                failed("download failed")
            }
        }
    }

    /// Build the agent input from one message, or an album of several.
    async fn build_inbound(&self, msgs: &[Value], auth: String) -> Inbound {
        let first = &msgs[0];
        let bot = self.bot();
        let private = str_at(first, "/chat/type") == Some("private");
        let chat_id = id_at(first, "/chat/id").unwrap_or_default();
        let mut parts: Vec<String> = Vec::new();
        let mut media: Vec<PathBuf> = Vec::new();
        let is_command = str_at(first, "/text").is_some_and(|t| t.trim_start().starts_with('/'));
        if !is_command {
            if let Some(ctx) = reply_context(first, &bot) {
                parts.push(ctx);
            }
            if let Some(r) = first.get("reply_to_message").filter(|r| r.get("forum_topic_created").is_none()) {
                if let Some(Ok(p)) = self.download(r).await {
                    media.push(p);
                }
            }
        }
        for m in msgs {
            for key in ["/text", "/caption"] {
                if let Some(t) = str_at(m, key) {
                    let t = if private { t.trim().to_string() } else { strip_mention(t, &bot) };
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
            if let (Some(lat), Some(lon)) = (m.pointer("/location/latitude"), m.pointer("/location/longitude")) {
                parts.push(format!("[location: {lat}, {lon}]"));
            }
            match self.download(m).await {
                Some(Ok(p)) => media.push(p),
                Some(Err(note)) => parts.push(note),
                None => {}
            }
        }
        let user = first.get("from").cloned().unwrap_or(Value::Null);
        let name = [str_at(&user, "/first_name"), str_at(&user, "/last_name")].into_iter().flatten().collect::<Vec<_>>().join(" ");
        let name = if name.is_empty() { str_at(&user, "/username").map(str::to_string) } else { Some(name) };
        let mut meta = json!({ "message_id": i64_at(first, "/message_id"), "is_group": !private });
        if let Some(t) = thread_of(first) {
            meta["message_thread_id"] = t.into();
        }
        if let Some(u) = str_at(&user, "/username") {
            meta["username"] = u.into();
        }
        Inbound {
            authorized: None,
            sender_id: id_at(&user, "/id").unwrap_or_default(),
            sender_name: name,
            chat_id,
            text: parts.join("\n"),
            media,
            is_dm: private,
            authorization_id: Some(auth),
            session_key: thread_of(first).and_then(|_| session_key_of(first)),
            meta,
        }
    }

    async fn on_messages(self: &Arc<Self>, msgs: &[Value]) {
        let gates: Vec<Gate> = msgs.iter().map(|m| self.gate_for(m)).collect();
        let me: Arc<dyn Channel> = self.clone();
        if let Some(auth) = gates.iter().find_map(|g| if let Gate::Accept(a) = g { Some(a.clone()) } else { None }) {
            let inbound = self.build_inbound(msgs, auth).await;
            let command = inbound.text.trim_start().starts_with('/');
            let react = (!command && !self.cfg.react.is_empty()).then(|| inbound.meta.get("message_id").and_then(Value::as_i64)).flatten();
            let target = Target { chat_id: inbound.chat_id.clone(), meta: inbound.meta.clone() };
            if let Some(id) = react {
                self.set_reaction(&inbound.chat_id, id, &self.cfg.react).await;
                self.reactions.lock().unwrap().entry(chat_key(&target)).or_default().push((inbound.chat_id.clone(), id));
            }
            if !self.ctx.receive(me, inbound).await && react.is_some() {
                self.clear_reactions(&chat_key(&target)).await;
            }
        } else if gates.contains(&Gate::Pair) {
            let m = &msgs[0];
            let mut meta = json!({ "message_id": i64_at(m, "/message_id"), "is_group": false });
            if let Some(t) = thread_of(m) {
                meta["message_thread_id"] = t.into();
            }
            let inbound = Inbound {
                sender_id: id_at(m, "/from/id").unwrap_or_default(),
                chat_id: id_at(m, "/chat/id").unwrap_or_default(),
                is_dm: true,
                meta,
                ..Default::default()
            };
            self.ctx.receive(me, inbound).await;
        }
    }

    /// An inline keyboard button was pressed: answer the query, remove the
    /// keyboard and treat the label as a message.
    async fn on_callback(self: &Arc<Self>, cq: &Value) {
        let Some(user) = cq.get("from") else { return };
        let msg = cq.get("message").cloned().unwrap_or(Value::Null);
        let Some(chat_id) = id_at(&msg, "/chat/id") else { return };
        let allow = self.ctx.list("allowFrom");
        let Some(auth) = sender_auth(user, &allow, &|id| self.ctx.is_allowed(id)) else { return };
        if let Some(id) = str_at(cq, "/id") {
            let _ = self.call("answerCallbackQuery", &json!({ "callback_query_id": id }), false).await;
        }
        // An inaccessible message has date 0 and cannot be edited.
        if i64_at(&msg, "/date").unwrap_or(0) != 0 {
            let body = json!({ "chat_id": chat_value(&chat_id), "message_id": i64_at(&msg, "/message_id"), "reply_markup": { "inline_keyboard": [] } });
            let _ = self.call("editMessageReplyMarkup", &body, false).await;
        }
        let private = str_at(&msg, "/chat/type") == Some("private");
        let mut meta = json!({ "is_group": !private, "is_callback": true });
        if let Some(t) = thread_of(&msg) {
            meta["message_thread_id"] = t.into();
        }
        let inbound = Inbound {
            sender_id: id_at(user, "/id").unwrap_or_default(),
            sender_name: Some([str_at(user, "/first_name"), str_at(user, "/last_name")].into_iter().flatten().collect::<Vec<_>>().join(" ")).filter(|n| !n.is_empty()).or_else(|| str_at(user, "/username").map(str::to_string)),
            chat_id,
            text: str_at(cq, "/data").unwrap_or("").to_string(),
            is_dm: private,
            authorization_id: Some(auth),
            session_key: thread_of(&msg).and_then(|_| session_key_of(&msg)),
            meta,
            ..Default::default()
        };
        let me: Arc<dyn Channel> = self.clone();
        self.ctx.receive(me, inbound).await;
    }

    // --- connection -------------------------------------------------------

    async fn register_commands(&self) {
        let mut commands = vec![json!({ "command": "start", "description": "Start" })];
        for (c, d) in punibot_core::commands::CHANNEL_COMMANDS {
            let desc: String = d.chars().take(256).collect();
            commands.push(json!({ "command": c.trim_start_matches('/'), "description": desc }));
        }
        if let Err(e) = self.call("setMyCommands", &json!({ "commands": commands }), false).await {
            eprintln!("telegram: could not register the command menu: {e}");
        }
    }

    async fn poll(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut offset: i64 = 0;
        let mut failures = 0u32;
        let mut conflicts = 0u32;
        loop {
            let body = json!({ "offset": offset, "timeout": POLL_TIMEOUT_SECS, "allowed_updates": self.allowed_updates() });
            let r = tokio::select! {
                r = self.api.call("getUpdates", &body, Duration::from_secs(POLL_TIMEOUT_SECS + 15)) => r,
                _ = stop.wait() => return Ok(()),
            };
            match r {
                Ok(list) => {
                    if failures > 0 || conflicts > 0 {
                        self.ctx.set_connected(None);
                    }
                    failures = 0;
                    conflicts = 0;
                    for u in list.as_array().into_iter().flatten() {
                        if let Some(id) = i64_at(u, "/update_id") {
                            offset = offset.max(id + 1);
                        }
                        self.dispatch(u.clone());
                    }
                }
                Err(e) if e.bad_token() => return Err(format!("Telegram rejected the bot token ({e}). Check it in Settings.")),
                Err(e) if e.code == 409 => {
                    conflicts += 1;
                    if e.description.to_ascii_lowercase().contains("webhook") {
                        let _ = self.api.call("deleteWebhook", &json!({ "drop_pending_updates": false }), CALL_TIMEOUT).await;
                    }
                    let msg = "Another program is receiving this bot's updates (a second punibot/nanobot instance or a webhook). Stop it, then enable the channel again.";
                    if conflicts >= 5 {
                        return Err(format!("{msg} Telegram said: {}", e.description));
                    }
                    self.ctx.set_reconnecting(msg);
                    if !stop.sleep(util::backoff(conflicts)).await {
                        return Ok(());
                    }
                }
                Err(e) => {
                    self.ctx.set_reconnecting(&format!("Telegram polling failed: {e}. Retrying."));
                    if !stop.sleep(util::backoff(failures)).await {
                        return Ok(());
                    }
                    failures += 1;
                }
            }
        }
    }

    async fn serve_webhook(self: Arc<Self>, mut stop: Stop, detail: String) -> Result<(), String> {
        let Some(wh) = self.cfg.webhook.as_ref() else { return Ok(()) };
        let listener = tokio::net::TcpListener::bind((wh.host.as_str(), wh.port))
            .await
            .map_err(|e| format!("Cannot listen on {}:{} for the Telegram webhook: {e}", wh.host, wh.port))?;
        let body = json!({
            "url": wh.url, "secret_token": wh.secret, "allowed_updates": self.allowed_updates(),
            "max_connections": wh.max_connections, "drop_pending_updates": false,
        });
        let mut attempt = 0;
        loop {
            let r = tokio::select! { r = self.api.call("setWebhook", &body, CALL_TIMEOUT) => r, _ = stop.wait() => return Ok(()) };
            match r {
                Ok(_) => break,
                Err(e) if !e.retryable() => return Err(format!("Telegram refused the webhook: {e}")),
                Err(e) => {
                    self.ctx.set_reconnecting(&format!("Cannot set the Telegram webhook: {e}. Retrying."));
                    if !stop.sleep(util::backoff(attempt)).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        }
        self.ctx.set_connected(Some(detail));
        loop {
            tokio::select! {
                a = listener.accept() => if let Ok((sock, _)) = a {
                    let me = self.clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(20), me.webhook_request(sock)).await;
                    });
                },
                _ = stop.wait() => return Ok(()),
            }
        }
    }

    /// One webhook HTTP request: POST to `webhookPath` with the secret header.
    async fn webhook_request(self: Arc<Self>, mut sock: tokio::net::TcpStream) {
        let Some(wh) = self.cfg.webhook.as_ref() else { return };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let head_end = loop {
            let Ok(n) = sock.read(&mut tmp).await else { return };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
            if buf.len() > 16 * 1024 {
                return;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.lines();
        let request = lines.next().unwrap_or("");
        let mut parts = request.split_whitespace();
        let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let headers: HashMap<String, String> =
            lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let status = if method != "POST" || path.split('?').next() != Some(wh.path.as_str()) {
            "404 Not Found"
        } else if headers.get("x-telegram-bot-api-secret-token") != Some(&wh.secret) {
            "401 Unauthorized"
        } else if len > 4 * 1024 * 1024 {
            "413 Payload Too Large"
        } else {
            "200 OK"
        };
        let mut update = None;
        if status == "200 OK" {
            let mut body = buf[head_end + 4..].to_vec();
            while body.len() < len {
                match sock.read(&mut tmp).await {
                    Ok(n) if n > 0 => body.extend_from_slice(&tmp[..n]),
                    _ => return,
                }
            }
            update = serde_json::from_slice::<Value>(&body[..len]).ok();
        }
        let _ = sock.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await;
        let _ = sock.shutdown().await;
        if let Some(u) = update {
            self.dispatch(u);
        }
    }
}

#[async_trait]
impl Channel for Telegram {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut attempt = 0;
        let empty = json!({});
        let me = loop {
            let r = tokio::select! { r = self.api.call("getMe", &empty, CALL_TIMEOUT) => r, _ = stop.wait() => return Ok(()) };
            match r {
                Ok(me) => break me,
                Err(e) if e.bad_token() => return Err(format!("Telegram rejected the bot token ({e}). Check the token from @BotFather.")),
                Err(e) => {
                    self.ctx.set_reconnecting(&format!("Cannot reach Telegram: {e}. Retrying."));
                    if !stop.sleep(util::backoff(attempt)).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        };
        *self.bot.lock().unwrap() = Bot { id: i64_at(&me, "/id").unwrap_or(0), username: str_at(&me, "/username").unwrap_or("").to_string() };
        let detail = format!("bot @{}", bot_name(&me));
        let me2 = self.clone();
        tokio::spawn(async move { me2.register_commands().await });
        let result = if self.cfg.webhook.is_some() {
            self.clone().serve_webhook(stop, detail).await
        } else {
            // Polling and a webhook exclude each other.
            let _ = self.api.call("deleteWebhook", &json!({ "drop_pending_updates": false }), CALL_TIMEOUT).await;
            self.ctx.set_connected(Some(detail));
            self.clone().poll(stop).await
        };
        self.workers.lock().unwrap().clear();
        for (_, h) in self.typing.lock().unwrap().drain() {
            h.abort();
        }
        result
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let t = &msg.target;
        let reply = self.reply_params(t, msg.kind);
        let mut parts = util::Parts::new();
        for path in &msg.media {
            while parts.file(path, self.send_media(t, path, reply.as_ref()).await).await {}
        }
        let mut text = msg.text.trim_end().to_string();
        if text.trim().is_empty() || text == "[empty message]" {
            return parts.end();
        }
        let keyboard = (self.cfg.keyboards && !msg.buttons.is_empty()).then(|| {
            let rows: Vec<Vec<Value>> =
                msg.buttons.iter().map(|r| r.iter().map(|b| json!({ "text": b, "callback_data": callback_data(b) })).collect()).collect();
            json!({ "inline_keyboard": rows })
        });
        if keyboard.is_none() && !msg.buttons.is_empty() {
            text = format!("{text}\n\n{}", buttons_as_text(&msg.buttons));
        }
        let chunks = if msg.kind == OutKind::ToolHint { format::tool_hint_chunks(&text) } else { format::html_chunks(&text) };
        let last = chunks.len().saturating_sub(1);
        for (i, c) in chunks.iter().enumerate() {
            let r = if i == 0 { reply.as_ref() } else { None };
            let k = if i == last { keyboard.as_ref() } else { None };
            // (While nothing is there, the manager may retry the whole message.)
            while parts.piece(&c.md, self.send_chunk(t, c, r, k, false).await.map(|_| ()).map_err(SendError::from)).await? {}
        }
        parts.end()
    }

    fn streaming(&self) -> bool {
        self.cfg.streaming
    }

    fn stream_interval(&self) -> Duration {
        self.cfg.interval
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let existing = self.streams.lock().unwrap().remove(stream_id);
        let mut st = existing.unwrap_or_else(|| Stream {
            target: target.clone(),
            key: chat_key(target),
            message_id: None,
            ids: Vec::new(),
            base: 0,
            prefix: String::new(),
            last_preview: String::new(),
            parts: util::Parts::new(),
            lost: false,
        });
        let r = self.stream_step(&mut st, text, done).await;
        if !done {
            self.streams.lock().unwrap().insert(stream_id.to_string(), st);
        }
        r
    }

    async fn stream_discard(&self, _target: &Target, stream_id: &str) {
        let Some(st) = self.streams.lock().unwrap().remove(stream_id) else { return };
        for id in st.ids {
            let body = json!({ "chat_id": chat_value(&st.target.chat_id), "message_id": id });
            let _ = self.call("deleteMessage", &body, false).await;
        }
    }

    async fn turn_started(&self, target: &Target) {
        self.start_typing(target);
    }

    async fn turn_finished(&self, target: &Target) {
        self.stop_typing(target);
        let key = chat_key(target);
        self.streams.lock().unwrap().retain(|_, s| s.key != key);
        self.clear_reactions(&key).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot() -> Bot {
        Bot { id: 999, username: "testbot".into() }
    }

    fn group_msg(text: &str, from: i64) -> Value {
        json!({ "message_id": 5, "chat": { "id": -100, "type": "supergroup" }, "from": { "id": from, "username": "alice" }, "text": text })
    }

    fn allow(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn check(msg: &Value, policy: GroupPolicy, list: &[&str]) -> Gate {
        let a = allow(list);
        gate(msg, &bot(), policy, &a, &|id| a.iter().any(|x| x == "*" || x == id))
    }

    #[test]
    fn private_chats_pair_unknown_senders() {
        let dm = json!({ "chat": { "id": 7, "type": "private" }, "from": { "id": 7, "username": "Bob" }, "text": "hi" });
        assert_eq!(check(&dm, GroupPolicy::Mention, &["7"]), Gate::Accept("7".into()));
        assert_eq!(check(&dm, GroupPolicy::Mention, &["@bob"]), Gate::Accept("@bob".into()));
        assert_eq!(check(&dm, GroupPolicy::Mention, &["7|Bob"]), Gate::Accept("7|Bob".into()));
        // His own entry, not the `*`: `/pairing` asks which of the two it was.
        assert_eq!(check(&dm, GroupPolicy::Mention, &["*", "@bob"]), Gate::Accept("@bob".into()));
        assert_eq!(check(&dm, GroupPolicy::Mention, &["*"]), Gate::Accept("7".into()));
        assert_eq!(check(&dm, GroupPolicy::Mention, &["8"]), Gate::Pair);
        let from_bot = json!({ "chat": { "id": 7, "type": "private" }, "from": { "id": 7, "is_bot": true }, "text": "hi" });
        assert_eq!(check(&from_bot, GroupPolicy::Open, &["*"]), Gate::Ignore);
    }

    #[test]
    fn group_policies() {
        let plain = group_msg("hello all", 1);
        assert_eq!(check(&plain, GroupPolicy::Mention, &["1"]), Gate::Ignore);
        assert_eq!(check(&plain, GroupPolicy::Open, &["1"]), Gate::Accept("1".into()));
        assert_eq!(check(&plain, GroupPolicy::Open, &["2"]), Gate::Ignore);
        assert_eq!(check(&plain, GroupPolicy::Allowlist, &["-100"]), Gate::Accept("-100".into()));
        assert_eq!(check(&plain, GroupPolicy::Allowlist, &["1"]), Gate::Accept("1".into()));
        assert_eq!(check(&plain, GroupPolicy::Allowlist, &["2"]), Gate::Ignore);

        assert_eq!(check(&group_msg("hey @TestBot look", 1), GroupPolicy::Mention, &["1"]), Gate::Accept("1".into()));
        let mut entity = group_msg("😀 @testbot", 1);
        entity["entities"] = json!([{ "type": "mention", "offset": 3, "length": 8 }]);
        assert!(mentions_bot(&entity, &bot()));
        let mut text_mention = group_msg("hey you", 1);
        text_mention["entities"] = json!([{ "type": "text_mention", "offset": 4, "length": 3, "user": { "id": 999 } }]);
        assert_eq!(check(&text_mention, GroupPolicy::Mention, &["1"]), Gate::Accept("1".into()));
        let mut caption = json!({ "chat": { "id": -100, "type": "group" }, "from": { "id": 1 }, "caption": "look @testbot" });
        caption["photo"] = json!([]);
        assert_eq!(check(&caption, GroupPolicy::Mention, &["1"]), Gate::Accept("1".into()));
        let mut reply = group_msg("and this?", 1);
        reply["reply_to_message"] = json!({ "message_id": 2, "from": { "id": 999 }, "text": "earlier" });
        assert_eq!(check(&reply, GroupPolicy::Mention, &["1"]), Gate::Accept("1".into()));
        // A mention does not help a sender who is not allowed.
        assert_eq!(check(&group_msg("@testbot hi", 3), GroupPolicy::Mention, &["1"]), Gate::Ignore);
    }

    #[test]
    fn group_commands() {
        assert_eq!(check(&group_msg("/stop", 1), GroupPolicy::Mention, &["1"]), Gate::Accept("1".into()));
        assert_eq!(check(&group_msg("/stop@testbot", 1), GroupPolicy::Mention, &["1"]), Gate::Accept("1".into()));
        assert_eq!(check(&group_msg("/stop@otherbot", 1), GroupPolicy::Open, &["1"]), Gate::Ignore);
        assert_eq!(check(&group_msg("/unknown", 1), GroupPolicy::Mention, &["1"]), Gate::Ignore);
    }

    #[test]
    fn topics_and_reply_context() {
        let topic = json!({ "message_id": 9, "message_thread_id": 42, "is_topic_message": true, "chat": { "id": -100, "type": "supergroup", "is_forum": true } });
        assert_eq!(thread_of(&topic), Some(42));
        assert_eq!(session_key_of(&topic).as_deref(), Some("telegram:-100:topic:42"));
        let plain_reply_thread = json!({ "message_thread_id": 42, "chat": { "id": -100, "type": "supergroup" } });
        assert_eq!(thread_of(&plain_reply_thread), None);
        assert_eq!(session_key_of(&plain_reply_thread).as_deref(), Some("telegram:-100"));

        let b = bot();
        let msg = |reply: Value| json!({ "text": "x", "reply_to_message": reply });
        assert_eq!(reply_context(&msg(json!({ "from": { "id": 999 }, "text": "hello" })), &b).as_deref(), Some("[Reply to bot: hello]"));
        assert_eq!(reply_context(&msg(json!({ "from": { "id": 1, "username": "al" }, "caption": "pic" })), &b).as_deref(), Some("[Reply to @al: pic]"));
        assert_eq!(reply_context(&msg(json!({ "from": { "id": 1, "first_name": "Al" }, "text": "t" })), &b).as_deref(), Some("[Reply to Al: t]"));
        assert_eq!(reply_context(&msg(json!({ "from": { "id": 1 }, "photo": [] })), &b), None);
        let long = reply_context(&msg(json!({ "text": "a".repeat(5000) })), &b).unwrap();
        assert!(long.ends_with("...]") && long.len() < 4100);
        assert_eq!(reply_context(&msg(json!({ "forum_topic_created": {}, "text": "Topic" })), &b), None);
    }

    #[test]
    fn mentions_are_stripped_and_media_is_found() {
        assert_eq!(strip_mention("@TestBot  what is up", &bot()), "what is up");
        assert_eq!(strip_mention("ask @testbot_fan too", &bot()), "ask @testbot_fan too");
        let photo = json!({ "photo": [{ "file_id": "s", "file_size": 10 }, { "file_id": "l", "file_size": 900 }, { "file_id": "m", "file_size": 50 }] });
        assert_eq!(media_of(&photo).map(|(f, k)| (f["file_id"].as_str().unwrap(), k)), Some(("l", "image")));
        let voice = json!({ "voice": { "file_id": "v", "mime_type": "audio/ogg" } });
        assert_eq!(media_of(&voice).map(|(_, k)| k), Some("voice"));
        assert_eq!(extension("voice", Some("audio/ogg"), None), ".ogg");
        assert_eq!(extension("file", Some("application/x-foo"), Some("report.tar.gz")), ".gz");
        assert_eq!(media_of(&json!({ "text": "hi" })).map(|(_, k)| k), None);
    }

    #[test]
    fn outbound_helpers() {
        assert_eq!(callback_data("short"), "short");
        let long = "é".repeat(40);
        let cut = callback_data(&long);
        assert!(cut.len() <= 64 && long.starts_with(&cut));
        assert_eq!(buttons_as_text(&[vec!["Yes".into(), "No".into()], vec![], vec!["Later".into()]]), "[Yes] [No]\n[Later]");
        assert_eq!(media_method("a.PNG", 100), ("sendPhoto", "photo"));
        assert_eq!(media_method("a.png", MAX_PHOTO + 1), ("sendDocument", "document"));
        assert_eq!(media_method("a.ogg", 1), ("sendVoice", "voice"));
        assert_eq!(media_method("a.pdf", 1), ("sendDocument", "document"));
        assert_eq!((upload_time(10).as_secs(), upload_time(MAX_UPLOAD).as_secs()), (300, 879));
        assert_eq!(chat_value("-100"), json!(-100));
        assert_eq!(chat_value("@chan"), json!("@chan"));
    }
}
