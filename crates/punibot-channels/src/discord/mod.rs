//! Discord: the gateway (v10, JSON over WebSocket) brings messages in, the
//! REST API (v10) sends replies, attachments, reactions and typing.
//! Ported from nanobot's `channels/discord/runtime.py` + `validation.py`.
//!
//! Hidden settings (for tests): `apiBase`, `gatewayUrl`.

mod gateway;
use crate::ws;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop, Target};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::util;

const API_BASE: &str = "https://discord.com/api/v10";
const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const MAX_MESSAGE_LEN: usize = 2000;
const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
const TYPING_INTERVAL: Duration = Duration::from_secs(8);
/// Stop the typing indicator after this long even if the turn never ends.
const TYPING_MAX: Duration = Duration::from_secs(600);
/// Message types that carry a user prompt: default and reply.
const USER_MESSAGE_TYPES: [u64; 2] = [0, 19];
/// Channel types of threads (announcement, public, private).
const THREAD_TYPES: [u64; 3] = [10, 11, 12];

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(Discord::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        let rest = Rest { http: ctx.http.clone(), api: cfg.api.clone(), auth: format!("Bot {}", cfg.token) };
        match rest.call(Method::GET, "/users/@me", None).await {
            Ok(me) => Ok(format!("bot @{}", user_name(&me))),
            Err(e) if e.message.starts_with("Discord HTTP 401") || e.message.starts_with("Discord HTTP 403") => {
                Err(format!("Discord rejected the bot token ({e})."))
            }
            Err(e) => Err(format!("Could not reach Discord now, try again later ({e}).")),
        }
    }
}

/// The `channels.discord` settings.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    token: String,
    api: String,
    gateway_url: String,
    intents: i64,
    allow_channels: Vec<String>,
    /// `mention` (default) or `open`.
    group_policy: String,
    read_receipt_emoji: String,
    working_emoji: String,
    working_emoji_delay: Duration,
    streaming: bool,
    reply_to_message: bool,
}

/// A string setting that may be set to "" on purpose (to turn a feature off).
fn str_setting(ctx: &ChannelContext, key: &str, default: &str) -> String {
    if ctx.value(key).is_some() { ctx.str(key) } else { default.to_string() }
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let token = ctx.str("token");
        let token = token.strip_prefix("Bot ").unwrap_or(&token).trim().to_string();
        if token.is_empty() {
            return Err("The Discord bot token is missing.".into());
        }
        let delay = ctx.float("workingEmojiDelay", 2.0);
        Ok(Self {
            token,
            api: ctx.str_or("apiBase", API_BASE).trim_end_matches('/').to_string(),
            gateway_url: ctx.str_or("gatewayUrl", GATEWAY_URL),
            intents: ctx.int("intents", 37377),
            allow_channels: ctx.list("allowChannels"),
            group_policy: ctx.str_or("groupPolicy", "mention").to_ascii_lowercase(),
            read_receipt_emoji: str_setting(ctx, "readReceiptEmoji", "👀"),
            working_emoji: str_setting(ctx, "workingEmoji", "🔧"),
            working_emoji_delay: Duration::from_secs_f64(if delay.is_finite() { delay.clamp(0.0, 600.0) } else { 2.0 }),
            streaming: ctx.bool("streaming", true),
            reply_to_message: ctx.bool("replyToMessage", false),
        })
    }
}

// ---------------------------------------------------------------------------
// REST

#[derive(Clone)]
struct Rest {
    http: reqwest::Client,
    api: String,
    auth: String,
}

/// Seconds from a rate-limit answer as a duration (bad values ignored).
fn seconds(s: Option<f64>) -> Option<Duration> {
    s.filter(|s| s.is_finite() && *s >= 0.0).map(|s| Duration::from_secs_f64(s.min(600.0)))
}

impl Rest {
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, format!("{}{path}", self.api)).header("Authorization", &self.auth).timeout(Duration::from_secs(60))
    }

    /// Call the API with an optional JSON body; returns the JSON answer.
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, SendError> {
        let req = self.request(method, path);
        let req = match body {
            Some(b) => req.json(&b),
            None => req.body(Vec::new()),
        };
        Self::answer(req.send().await?).await
    }

    async fn answer(resp: reqwest::Response) -> Result<Value, SendError> {
        let status = resp.status().as_u16();
        let header_wait = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<f64>().ok());
        let text = resp.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let detail = body.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| text.chars().take(200).collect());
        let mut e = SendError::from_status(status, format!("Discord HTTP {status}: {detail}"));
        if status == 429 {
            e.retry_after = seconds(body.get("retry_after").and_then(Value::as_f64).or(header_wait));
        }
        Err(e)
    }
}

/// A user's display name: global name, else username.
fn user_name(user: &Value) -> String {
    ["global_name", "username"]
        .iter()
        .find_map(|k| user.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or("unknown")
        .to_string()
}

fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn reaction_path(channel: &str, message: &str, emoji: &str) -> String {
    format!("/channels/{channel}/messages/{message}/reactions/{}/@me", urlencoding::encode(emoji))
}

// ---------------------------------------------------------------------------
// Inbound rules (pure, unit tested)

/// `allowChannels`: empty allows all; a thread passes when its parent is listed.
pub(crate) fn channel_allowed(allow: &[String], channel_id: &str, parent: Option<&str>) -> bool {
    allow.is_empty() || allow.iter().any(|a| a == channel_id || Some(a.as_str()) == parent)
}

/// Whether a guild message is addressed to the bot: a mention (user list or
/// `<@id>` / `<@!id>` in the text) or a reply to one of its messages.
pub(crate) fn mentions_bot(msg: &Value, content: &str, bot_id: &str) -> bool {
    let listed = msg.get("mentions").and_then(Value::as_array).is_some_and(|a| a.iter().any(|u| str_of(&u["id"]) == bot_id));
    listed
        || content.contains(&format!("<@{bot_id}>"))
        || content.contains(&format!("<@!{bot_id}>"))
        || msg.pointer("/referenced_message/author/id").map(str_of).as_deref() == Some(bot_id)
}

/// `groupPolicy` for guild messages: `open` answers everything, `mention`
/// only messages addressed to the bot.
pub(crate) fn should_respond_in_group(policy: &str, msg: &Value, content: &str, bot_id: &str) -> bool {
    policy != "mention" || mentions_bot(msg, content, bot_id)
}

/// Remove the bot's mentions from the text.
pub(crate) fn strip_mention(content: &str, bot_id: &str) -> String {
    content.replace(&format!("<@{bot_id}>"), "").replace(&format!("<@!{bot_id}>"), "").trim().to_string()
}

/// Message text plus attachment markers, or "[empty message]".
pub(crate) fn compose(content: &str, markers: &[String]) -> String {
    let parts: Vec<&str> = std::iter::once(content).chain(markers.iter().map(String::as_str)).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() { "[empty message]".into() } else { parts.join("\n") }
}

/// The parent channel of a thread (`None` for other channels).
pub(crate) fn thread_parent(channel: &Value) -> Option<String> {
    let kind = channel.get("type").and_then(Value::as_u64)?;
    THREAD_TYPES.contains(&kind).then(|| str_of(&channel["parent_id"])).filter(|p| !p.is_empty())
}

fn chunks(text: &str) -> Vec<String> {
    if text.trim().is_empty() { Vec::new() } else { split_message(text, MAX_MESSAGE_LEN, true) }
}

/// Buttons as text lines (Discord gets no components from nanobot either).
fn buttons_as_text(rows: &[Vec<String>]) -> String {
    rows.iter().map(|r| r.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------
// The driver

/// A streamed answer being edited in place.
#[derive(Clone)]
struct Streamed {
    channel: String,
    message_id: String,
    /// The text the message shows now (first chunk).
    shown: String,
    /// Discord wants no more changes before this moment.
    not_before: Option<Instant>,
}

pub struct Discord {
    ctx: ChannelContext,
    cfg: Settings,
    rest: Rest,
    /// The bot's own user id, from READY.
    me: Mutex<Option<String>>,
    /// Channel id → parent channel id for threads (`None`: not a thread).
    parents: Mutex<HashMap<String, Option<String>>>,
    streams: Mutex<HashMap<String, Streamed>>,
    /// `channel:message` of messages accepted since their turn started; only
    /// these get reactions (not old targets reused by cron).
    fresh: Mutex<HashSet<String>>,
    /// Per channel: the typing loop, the delayed working emoji, and the
    /// message carrying our reactions.
    typing: Mutex<HashMap<String, JoinHandle<()>>>,
    working: Mutex<HashMap<String, JoinHandle<()>>>,
    reacted: Mutex<HashMap<String, String>>,
    chats: util::InOrder,
}

impl Discord {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        let rest = Rest { http: ctx.http.clone(), api: cfg.api.clone(), auth: format!("Bot {}", cfg.token) };
        Self {
            ctx,
            cfg,
            rest,
            me: Mutex::new(None),
            parents: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            fresh: Mutex::new(HashSet::new()),
            typing: Mutex::new(HashMap::new()),
            working: Mutex::new(HashMap::new()),
            reacted: Mutex::new(HashMap::new()),
            chats: util::InOrder::default(),
        }
    }

    /// Remember who we are (READY); returns the bot's name.
    fn set_me(&self, user: &Value) -> String {
        let id = str_of(&user["id"]);
        *self.me.lock().unwrap() = (!id.is_empty()).then_some(id);
        user_name(user)
    }

    /// The proxy for the gateway WebSocket when `useProxy` is on.
    async fn ws_proxy(&self) -> Option<String> {
        if !self.ctx.bool("useProxy", false) {
            return None;
        }
        self.ctx.proxy_url()
    }

    /// Gateway events other than READY/RESUMED.
    fn dispatch(self: &Arc<Self>, event: &str, data: Value) {
        match event {
            "MESSAGE_CREATE" => {
                let me = self.me.lock().unwrap().clone().unwrap_or_default();
                let words = strip_mention(data.get("content").and_then(Value::as_str).unwrap_or(""), &me);
                let channel = str_of(&data["channel_id"]);
                self.chats.run(&channel, &words, |place| self.clone().on_message(data, place));
            }
            "GUILD_CREATE" => {
                for ch in data.get("threads").and_then(Value::as_array).into_iter().flatten() {
                    self.remember_channel(ch);
                }
            }
            "THREAD_CREATE" | "THREAD_UPDATE" | "CHANNEL_CREATE" | "CHANNEL_UPDATE" => self.remember_channel(&data),
            "THREAD_DELETE" | "CHANNEL_DELETE" => {
                self.parents.lock().unwrap().remove(&str_of(&data["id"]));
            }
            _ => {}
        }
    }

    fn remember_channel(&self, ch: &Value) {
        let id = str_of(&ch["id"]);
        if id.is_empty() {
            return;
        }
        let mut parents = self.parents.lock().unwrap();
        if parents.len() > 10_000 {
            parents.clear();
        }
        parents.insert(id, thread_parent(ch));
    }

    /// The parent of a thread, looked up once per channel.
    async fn parent_of(&self, channel_id: &str) -> Option<String> {
        if let Some(p) = self.parents.lock().unwrap().get(channel_id) {
            return p.clone();
        }
        match self.rest.call(Method::GET, &format!("/channels/{channel_id}"), None).await {
            Ok(ch) => {
                self.remember_channel(&ch);
                thread_parent(&ch)
            }
            Err(e) => {
                eprintln!("discord: channel {channel_id} lookup failed: {e}");
                None
            }
        }
    }

    async fn on_message(self: Arc<Self>, msg: Value, place: util::Place) {
        let Some(bot_id) = self.me.lock().unwrap().clone() else { return };
        let author = str_of(&msg["author"]["id"]);
        // Only our own messages are ignored; other bots may talk to us (as in nanobot).
        if author.is_empty() || author == bot_id {
            return;
        }
        if !USER_MESSAGE_TYPES.contains(&msg.get("type").and_then(Value::as_u64).unwrap_or(0)) {
            return;
        }
        let channel_id = str_of(&msg["channel_id"]);
        if channel_id.is_empty() {
            return;
        }
        let guild_id = Some(str_of(&msg["guild_id"])).filter(|g| !g.is_empty());
        let in_guild = guild_id.is_some();
        let allowed = self.ctx.is_allowed(&author);
        // Unknown senders in guilds are dropped quietly; in DMs core sends a pairing code.
        if in_guild && !allowed {
            return;
        }
        let parent = if in_guild { self.parent_of(&channel_id).await } else { None };
        if !channel_allowed(&self.cfg.allow_channels, &channel_id, parent.as_deref()) {
            return;
        }
        let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
        if in_guild && !should_respond_in_group(&self.cfg.group_policy, &msg, content, &bot_id) {
            return;
        }
        let message_id = str_of(&msg["id"]);
        let (media, markers) = if allowed { self.download_attachments(&msg).await } else { (Vec::new(), Vec::new()) };
        let mut meta = json!({
            "message_id": message_id,
            "guild_id": guild_id,
            "reply_to": msg.pointer("/message_reference/message_id").map(str_of),
        });
        let mut session_key = None;
        if let Some(p) = &parent {
            meta["parent_channel_id"] = json!(p);
            meta["thread_id"] = json!(channel_id);
            session_key = Some(format!("discord:{p}:thread:{channel_id}"));
        }
        let inbound = Inbound {
            authorized: None,
            sender_id: author,
            sender_name: Some(user_name(&msg["author"])),
            chat_id: channel_id.clone(),
            text: compose(&strip_mention(content, &bot_id), &markers),
            media,
            is_dm: !in_guild,
            authorization_id: None,
            session_key,
            meta,
        };
        if allowed && util::calls_off(&self.ctx, &*self, &inbound, &place).await || !place.goes_on() {
            return;
        }
        if allowed {
            self.fresh.lock().unwrap().insert(format!("{channel_id}:{message_id}"));
        }
        let me: Arc<dyn Channel> = self.clone();
        self.ctx.receive(me, inbound).await;
    }

    /// Download attachments into the media folder; returns paths and text markers.
    async fn download_attachments(&self, msg: &Value) -> (Vec<PathBuf>, Vec<String>) {
        let mut media = Vec::new();
        let mut markers = Vec::new();
        let dir = self.ctx.media_dir();
        for a in msg.get("attachments").and_then(Value::as_array).into_iter().flatten() {
            let name = a.get("filename").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("attachment");
            if a.get("size").and_then(Value::as_u64).unwrap_or(0) > MAX_ATTACHMENT_BYTES {
                markers.push(format!("[attachment: {name} - too large]"));
                continue;
            }
            let url = a.get("url").and_then(Value::as_str).unwrap_or("");
            let hint = format!("{}_{name}", str_of(&a["id"]));
            match util::download(&self.ctx.http, url, None, &dir, &hint, MAX_ATTACHMENT_BYTES).await {
                Ok(path) => {
                    markers.push(format!("[attachment: {}]", path.file_name().unwrap_or_default().to_string_lossy()));
                    media.push(path);
                }
                Err(e) => {
                    eprintln!("discord: attachment {name} not downloaded: {e}");
                    markers.push(format!("[attachment: {name} - download failed]"));
                }
            }
        }
        (media, markers)
    }

    /// The message to reply to (`replyToMessage`), not for progress or tool hints.
    fn reply_reference(&self, target: &Target, kind: OutKind) -> Option<String> {
        if !self.cfg.reply_to_message || matches!(kind, OutKind::Progress | OutKind::ToolHint) {
            return None;
        }
        target.meta_str("message_id").map(str::to_string)
    }

    /// The body of a new message. Discord takes none twice with the same `nonce`:
    /// one that is tried again may be there, and only the word of it got lost.
    fn new_message(mut body: Value, reference: Option<&str>) -> Value {
        body["nonce"] = json!(uuid::Uuid::new_v4().simple().to_string()[..24]);
        body["enforce_nonce"] = json!(true);
        if let Some(id) = reference {
            body["message_reference"] = json!({ "message_id": id, "fail_if_not_exists": false });
            body["allowed_mentions"] = json!({ "parse": ["users", "roles", "everyone"], "replied_user": false });
        }
        body
    }

    /// Post a text message (`new_message`); returns its id.
    async fn post_message(&self, channel: &str, body: &Value) -> Result<String, SendError> {
        let path = format!("/channels/{channel}/messages");
        let sent = util::patiently(|| self.rest.call(Method::POST, &path, Some(body.clone()))).await?;
        Ok(str_of(&sent["id"]))
    }

    /// Post a text in its pieces. Once something of the message is there (`parts`),
    /// each of them is tried again by itself.
    async fn post_pieces(&self, channel: &str, pieces: &[String], reference: Option<&str>, parts: &mut util::Parts<'_>) -> Result<(), SendError> {
        for (i, piece) in pieces.iter().enumerate() {
            let body = Self::new_message(json!({ "content": piece }), reference.filter(|_| i == 0));
            while parts.piece(piece, self.post_message(channel, &body).await.map(|_| ())).await? {}
        }
        Ok(())
    }

    /// Post one file (at most 20 MB) as a message attachment. `payload` is the
    /// message it comes with (`new_message`).
    async fn post_file(&self, channel: &str, path: &Path, payload: &Value) -> Result<(), SendError> {
        let meta = std::fs::metadata(path).map_err(|e| SendError::fatal(format!("cannot be read: {e}")))?;
        if !meta.is_file() {
            return Err(SendError::fatal("it is not a file"));
        }
        if meta.len() > MAX_ATTACHMENT_BYTES {
            return Err(SendError::fatal(too_large(MAX_ATTACHMENT_BYTES, "Discord")));
        }
        util::patiently(|| async {
            let form = reqwest::multipart::Form::new()
                .text("payload_json", payload.to_string())
                .part("files[0]", util::file_part(path).map_err(SendError::fatal)?);
            let req = self.rest.request(Method::POST, &format!("/channels/{channel}/messages")).multipart(form);
            Rest::answer(req.send().await?).await.map(|_| ())
        })
        .await
    }

    fn stop_tasks(&self, channel: &str) {
        for map in [&self.typing, &self.working] {
            if let Some(h) = map.lock().unwrap().remove(channel) {
                h.abort();
            }
        }
    }
}

#[async_trait]
impl Channel for Discord {
    async fn run(self: Arc<Self>, stop: Stop) -> Result<(), String> {
        let result = gateway::run(self.clone(), stop).await;
        let channels: Vec<String> = self.typing.lock().unwrap().keys().chain(self.working.lock().unwrap().keys()).cloned().collect();
        for c in channels {
            self.stop_tasks(&c);
        }
        result
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let channel = &msg.target.chat_id;
        let reference = self.reply_reference(&msg.target, msg.kind);
        let mut parts = util::Parts::new();
        for path in &msg.media {
            let payload = Self::new_message(json!({}), reference.as_deref().filter(|_| !parts.begun()));
            while parts.file(path, self.post_file(channel, path, &payload).await).await {}
        }
        let mut text = msg.text.clone();
        if !msg.buttons.is_empty() {
            text = format!("{}\n\n{}", text.trim_end(), buttons_as_text(&msg.buttons));
        }
        let reference = reference.as_deref().filter(|_| !parts.begun());
        self.post_pieces(channel, &chunks(&text), reference, &mut parts).await?;
        parts.end()
    }

    fn streaming(&self) -> bool {
        self.cfg.streaming
    }

    fn stream_interval(&self) -> Duration {
        Duration::from_millis(800)
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let pieces = chunks(text);
        let Some(first) = pieces.first() else { return Ok(()) };
        let existing = self.streams.lock().unwrap().get(stream_id).cloned();
        let Some(mut s) = existing else {
            let reference = self.reply_reference(target, OutKind::Answer);
            if done {
                // Never shown: send the whole answer as normal messages.
                return self.post_pieces(&target.chat_id, &pieces, reference.as_deref(), &mut util::Parts::new()).await;
            }
            let id = self.post_message(&target.chat_id, &Self::new_message(json!({ "content": first }), reference.as_deref())).await?;
            let s = Streamed { channel: target.chat_id.clone(), message_id: id, shown: first.clone(), not_before: None };
            self.streams.lock().unwrap().insert(stream_id.to_string(), s);
            return Ok(());
        };
        // While streaming the message shows the first 2000 characters; the
        // rest is sent as new messages when the stream ends.
        let path = format!("/channels/{}/messages/{}", s.channel, s.message_id);
        if !done {
            if *first == s.shown || s.not_before.is_some_and(|t| Instant::now() < t) {
                return Ok(());
            }
            let r = self.rest.call(Method::PATCH, &path, Some(json!({ "content": first }))).await;
            match &r {
                Ok(_) => s.shown = first.clone(),
                // Discord allows few changes of a message: the next one waits,
                // or the last, which matters, would be refused as well.
                Err(e) => s.not_before = e.retry_after.map(|w| Instant::now() + w),
            }
            self.streams.lock().unwrap().insert(stream_id.to_string(), s);
            return r.map(|_| ());
        }
        self.streams.lock().unwrap().remove(stream_id);
        let mut anew = false;
        if *first != s.shown {
            // The end of the answer: what is refused now is tried until it is there.
            let mut tries = 0;
            let last = loop {
                tries += 1;
                match util::patiently(|| self.rest.call(Method::PATCH, &path, Some(json!({ "content": first })))).await {
                    Err(e) if e.retryable && e.retry_after.is_none() && tries < 3 => tokio::time::sleep(util::backoff(tries - 1)).await,
                    r => break r,
                }
            };
            if let Err(e) = last {
                // The message cannot be changed (somebody has deleted it, or the
                // wait is too long): the answer comes as a new one, whole.
                eprintln!("discord: the last change of an answer failed, sending it anew: {e}");
                anew = true;
            }
        }
        // The chat has seen the beginning: nobody sends this answer as a whole
        // again, so the rest is tried here until it is there.
        let mut parts = util::Parts::new();
        parts.said(if anew { &s.shown } else { first });
        if anew {
            self.post_pieces(&s.channel, &pieces[..1], None, &mut parts).await?;
            // (Else its first half would stand there twice.)
            let _ = self.rest.call(Method::DELETE, &path, None).await;
        }
        self.post_pieces(&s.channel, &pieces[1..], None, &mut parts).await
    }

    async fn stream_discard(&self, _target: &Target, stream_id: &str) {
        let s = self.streams.lock().unwrap().remove(stream_id);
        if let Some(s) = s {
            let _ = self.rest.call(Method::DELETE, &format!("/channels/{}/messages/{}", s.channel, s.message_id), None).await;
        }
    }

    async fn turn_started(&self, target: &Target) {
        let channel = target.chat_id.clone();
        self.stop_tasks(&channel);
        // Typing indicator, renewed every 8 s until the turn ends.
        let rest = self.rest.clone();
        let path = format!("/channels/{channel}/typing");
        let typing = tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            while started.elapsed() < TYPING_MAX {
                if let Err(e) = rest.call(Method::POST, &path, None).await {
                    if !e.retryable {
                        return;
                    }
                }
                tokio::time::sleep(TYPING_INTERVAL).await;
            }
        });
        self.typing.lock().unwrap().insert(channel.clone(), typing);

        // Reactions only on a message that just came in.
        let Some(message) = target.meta_str("message_id").map(str::to_string) else { return };
        if !self.fresh.lock().unwrap().remove(&format!("{channel}:{message}")) {
            return;
        }
        if !self.cfg.read_receipt_emoji.is_empty() {
            let path = reaction_path(&channel, &message, &self.cfg.read_receipt_emoji);
            if let Err(e) = self.rest.call(Method::PUT, &path, None).await {
                eprintln!("discord: read receipt reaction failed: {e}");
            }
        }
        self.reacted.lock().unwrap().insert(channel.clone(), message.clone());
        if !self.cfg.working_emoji.is_empty() {
            let rest = self.rest.clone();
            let delay = self.cfg.working_emoji_delay;
            let path = reaction_path(&channel, &message, &self.cfg.working_emoji);
            let task = tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = rest.call(Method::PUT, &path, None).await;
            });
            self.working.lock().unwrap().insert(channel, task);
        }
    }

    async fn turn_finished(&self, target: &Target) {
        let channel = &target.chat_id;
        self.stop_tasks(channel);
        let message = self.reacted.lock().unwrap().remove(channel);
        if let Some(message) = message {
            for emoji in [&self.cfg.read_receipt_emoji, &self.cfg.working_emoji] {
                if !emoji.is_empty() {
                    let _ = self.rest.call(Method::DELETE, &reaction_path(channel, &message, emoji), None).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mention_policy() {
        let bot = "999";
        let plain = json!({ "content": "hello", "mentions": [] });
        assert!(!should_respond_in_group("mention", &plain, "hello", bot));
        assert!(should_respond_in_group("open", &plain, "hello", bot));
        let listed = json!({ "mentions": [{ "id": "999" }] });
        assert!(should_respond_in_group("mention", &listed, "hi", bot));
        assert!(mentions_bot(&json!({}), "<@!999> hi", bot));
        assert!(mentions_bot(&json!({}), "<@999> hi", bot));
        assert!(!mentions_bot(&json!({}), "<@9999> hi", bot));
        let reply = json!({ "referenced_message": { "author": { "id": "999" } } });
        assert!(mentions_bot(&reply, "sure?", bot));
        let reply_other = json!({ "referenced_message": { "author": { "id": "1" } } });
        assert!(!mentions_bot(&reply_other, "sure?", bot));
    }

    #[test]
    fn mentions_are_stripped() {
        assert_eq!(strip_mention("<@999> what is up <@!999>", "999"), "what is up");
        assert_eq!(strip_mention("<@1> hi", "999"), "<@1> hi");
    }

    #[test]
    fn allow_channels_accept_thread_parents() {
        let allow = vec!["100".to_string()];
        assert!(channel_allowed(&[], "5", None));
        assert!(channel_allowed(&allow, "100", None));
        assert!(channel_allowed(&allow, "555", Some("100")));
        assert!(!channel_allowed(&allow, "555", Some("200")));
        assert!(!channel_allowed(&allow, "555", None));
    }

    #[test]
    fn threads_have_parents() {
        assert_eq!(thread_parent(&json!({ "id": "5", "type": 11, "parent_id": "100" })), Some("100".into()));
        // A text channel's parent_id is its category, not a thread parent.
        assert_eq!(thread_parent(&json!({ "id": "5", "type": 0, "parent_id": "77" })), None);
    }

    #[test]
    fn content_and_chunks() {
        assert_eq!(compose("", &[]), "[empty message]");
        assert_eq!(compose("hi", &["[attachment: a.png]".into()]), "hi\n[attachment: a.png]");
        assert!(chunks("").is_empty());
        let long = "word ".repeat(1000);
        let parts = chunks(&long);
        assert!(parts.len() >= 3);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= MAX_MESSAGE_LEN));
    }

    #[test]
    fn reaction_paths_encode_emoji() {
        assert_eq!(reaction_path("1", "2", "👀"), "/channels/1/messages/2/reactions/%F0%9F%91%80/@me");
    }

    #[test]
    fn rate_limit_seconds() {
        assert_eq!(seconds(Some(1.5)), Some(Duration::from_millis(1500)));
        assert_eq!(seconds(Some(-1.0)), None);
        assert_eq!(seconds(Some(f64::NAN)), None);
    }
}
