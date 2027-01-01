//! Slack: Socket Mode (a WebSocket opened with the app token) brings events
//! in, the Web API (bot token) sends replies, files and reactions.
//! Ported from nanobot's `channels/slack/runtime.py` + `validation.py`.
//!
//! Access: people in `allowFrom` (for direct messages also `dm.allowFrom`;
//! `*` is everybody) and those approved by pairing. A stranger who writes in
//! private gets a pairing code, in a channel he is not answered. nanobot lets
//! everybody in by default; here only `dm.policy: open` and `groupPolicy: open`
//! do, and `groupPolicy: allowlist` in the channels of `groupAllowFrom`; a
//! non-empty `allowFrom` still limits who may talk to the bot then. As on the
//! other channels, `groupPolicy: mention` says when the bot answers, not whom.
//! Hidden setting (for tests): `apiBase`.

pub mod mrkdwn;
use crate::ws;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop, Target};
use punibot_core::say;
use regex::Regex;
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::util::{self, beside::{about_a_topic, Beside}};

const API_BASE: &str = "https://slack.com/api";
/// Slack accepts ~40k characters per message; leave a margin.
const MAX_MESSAGE_LEN: usize = 39_000;
/// Block Kit section text limit.
const SECTION_TEXT_MAX_LEN: usize = 3_000;
const MAX_DOWNLOAD_BYTES: u64 = 50 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const PING_EVERY: Duration = Duration::from_secs(30);
/// Reconnect when nothing (not even a pong) arrived for this long.
const SILENCE_LIMIT: Duration = Duration::from_secs(90);
const THREAD_CONTEXT_CACHE_LIMIT: usize = 10_000;
const SEEN_LIMIT: usize = 1_000;

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "slack"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(Slack::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        if !cfg.bot_token.starts_with("xoxb-") {
            return Err("The bot token should start with xoxb- (OAuth & Permissions → Bot User OAuth Token).".into());
        }
        if !cfg.app_token.starts_with("xapp-") {
            return Err("The app token should start with xapp- (Basic Information → App-Level Tokens, scope connections:write).".into());
        }
        let api = Api { http: ctx.http.clone(), base: cfg.api.clone() };
        let me = api.call("auth.test", &cfg.bot_token, json!({}), false).await.map_err(|e| unreachable_or(e, "Slack rejected the bot token"))?;
        api.call("apps.connections.open", &cfg.app_token, json!({}), false)
            .await
            .map_err(|e| unreachable_or(e, "Slack rejected the app token (Socket Mode must be on)"))?;
        let user = me.get("user").and_then(Value::as_str).unwrap_or("bot");
        Ok(match me.get("team").and_then(Value::as_str) {
            Some(team) => format!("bot @{user} in {team}"),
            None => format!("bot @{user}"),
        })
    }
}

fn unreachable_or(e: SendError, rejected: &str) -> String {
    if e.retryable { format!("Could not reach Slack now, try again later ({e}).") } else { format!("{rejected}: {e}") }
}

/// The `channels.slack` settings.
#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    bot_token: String,
    app_token: String,
    api: String,
    reply_in_thread: bool,
    react_emoji: String,
    done_emoji: String,
    include_thread_context: bool,
    thread_context_limit: i64,
    allow_from: Vec<String>,
    /// `mention` (default), `open` or `allowlist`.
    group_policy: String,
    group_allow_from: Vec<String>,
    group_require_mention: bool,
    dm_enabled: bool,
    /// `allowlist` (default) or `open`.
    dm_policy: String,
    dm_allow_from: Vec<String>,
}

/// A string setting that may be set to "" on purpose (to turn a feature off).
fn str_setting(ctx: &ChannelContext, key: &str, default: &str) -> String {
    if ctx.value(key).is_some() { ctx.str(key).trim_matches(':').to_string() } else { default.to_string() }
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let (allow_from, dm_allow_from) = (ctx.list("allowFrom"), ctx.list("dm.allowFrom"));
        // Nobody gets in unseen, unless the owner says so: with this policy or with a `*`.
        let everybody = allow_from.iter().chain(&dm_allow_from).any(|a| a == "*");
        let dm_policy = ctx.str_or("dm.policy", if everybody { "open" } else { "allowlist" }).to_ascii_lowercase();
        let s = Self {
            bot_token: ctx.str("botToken"),
            app_token: ctx.str("appToken"),
            api: ctx.str_or("apiBase", API_BASE).trim_end_matches('/').to_string(),
            reply_in_thread: ctx.bool("replyInThread", true),
            react_emoji: str_setting(ctx, "reactEmoji", "eyes"),
            done_emoji: str_setting(ctx, "doneEmoji", "white_check_mark"),
            include_thread_context: ctx.bool("includeThreadContext", true),
            thread_context_limit: ctx.int("threadContextLimit", 20),
            allow_from,
            group_policy: ctx.str_or("groupPolicy", "mention").to_ascii_lowercase(),
            group_allow_from: ctx.list("groupAllowFrom"),
            group_require_mention: ctx.bool("groupRequireMention", false),
            dm_enabled: ctx.bool("dm.enabled", true),
            dm_policy,
            dm_allow_from,
        };
        if s.bot_token.is_empty() || s.app_token.is_empty() {
            return Err("Slack needs both the bot token (xoxb-…) and the app token (xapp-…).".into());
        }
        let mode = ctx.str_or("mode", "socket");
        if mode != "socket" {
            return Err(format!("Slack mode '{mode}' is not supported; use Socket Mode."));
        }
        Ok(s)
    }
}

// ---------------------------------------------------------------------------
// Web API

#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    base: String,
}

/// Seconds from a `Retry-After` header as a duration.
fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    let secs = resp.headers().get("retry-after")?.to_str().ok()?.trim().parse::<f64>().ok()?;
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs.min(600.0)))
}

/// Form fields from a JSON object (non-string values as JSON text).
fn form_fields(params: &Value) -> Vec<(String, String)> {
    params
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
        .collect()
}

impl Api {
    /// Call a Web API method (`json`: JSON body, else form fields). Errors:
    /// HTTP 429 / `ratelimited` and 5xx are retryable, `ok: false` is not.
    async fn call(&self, method: &str, token: &str, params: Value, json_body: bool) -> Result<Value, SendError> {
        let req = self.http.post(format!("{}/{method}", self.base)).bearer_auth(token).timeout(Duration::from_secs(30));
        let req = if json_body { req.json(&params) } else { req.form(&form_fields(&params)) };
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let wait = retry_after(&resp);
        if status == 429 {
            return Err(SendError { message: format!("Slack {method}: rate limited"), retryable: true, retry_after: wait.or(Some(Duration::from_secs(1))) });
        }
        if !(200..300).contains(&status) {
            return Err(SendError::from_status(status, format!("Slack {method}: HTTP {status}")));
        }
        let body: Value = resp.json().await.map_err(|e| SendError::retry(format!("Slack {method}: bad answer: {e}")))?;
        if body.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(body);
        }
        let error = body.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
        let message = format!("Slack {method}: {error}");
        Err(match error {
            "ratelimited" => SendError { message, retryable: true, retry_after: wait.or(Some(Duration::from_secs(1))) },
            "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout" => SendError::retry(message),
            _ => SendError::fatal(message),
        })
    }
}

// ---------------------------------------------------------------------------
// Inbound rules (pure, unit tested)

/// The `allowFrom` list core checks for this message (`*` = everyone), or
/// `None` when the message is dropped (DMs off, channel not allowlisted).
/// Paired senders are allowed by core as well.
pub(crate) fn allow_list(cfg: &Settings, channel_type: &str, chat_id: &str) -> Option<Vec<String>> {
    // A policy that opens the door opens it for everybody, unless `allowFrom` names people.
    let open = || if cfg.allow_from.is_empty() { vec!["*".to_string()] } else { cfg.allow_from.clone() };
    if channel_type == "im" {
        if !cfg.dm_enabled {
            return None;
        }
        if cfg.dm_policy == "open" {
            return Some(open());
        }
        return Some(cfg.dm_allow_from.iter().chain(&cfg.allow_from).filter(|a| *a != "*").cloned().collect());
    }
    match cfg.group_policy.as_str() {
        "open" => Some(open()),
        "allowlist" => cfg.group_allow_from.iter().any(|c| c == chat_id).then(open),
        _ => Some(cfg.allow_from.clone()),
    }
}

pub(crate) fn is_mention(event_type: &str, text: &str, bot_id: Option<&str>) -> bool {
    event_type == "app_mention" || bot_id.is_some_and(|id| text.contains(&format!("<@{id}>")))
}

/// `groupPolicy` for channel messages.
pub(crate) fn should_respond_in_channel(cfg: &Settings, event_type: &str, text: &str, chat_id: &str, bot_id: Option<&str>) -> bool {
    match cfg.group_policy.as_str() {
        "open" => true,
        "mention" => is_mention(event_type, text, bot_id),
        "allowlist" => {
            cfg.group_allow_from.iter().any(|c| c == chat_id) && (!cfg.group_require_mention || is_mention(event_type, text, bot_id))
        }
        _ => false,
    }
}

/// Remove `<@BOT>` mentions (and the space after them).
pub(crate) fn strip_mention(text: &str, bot_id: Option<&str>) -> String {
    let Some(id) = bot_id.filter(|id| !id.is_empty()) else { return text.to_string() };
    match Regex::new(&format!(r"<@{}>\s*", regex::escape(id))) {
        Ok(re) => re.replace_all(text, "").trim().to_string(),
        Err(_) => text.to_string(),
    }
}

/// The thread to answer in: the message's thread, or (with `replyInThread`)
/// a new thread on a channel message. DM roots stay unthreaded.
pub(crate) fn reply_thread(cfg: &Settings, channel_type: &str, event_ts: Option<&str>, raw_thread_ts: Option<&str>) -> Option<String> {
    raw_thread_ts
        .or_else(|| if cfg.reply_in_thread && channel_type != "im" { event_ts } else { None })
        .map(str::to_string)
}

/// Thread messages before the current one, as "- <@U1>: text" lines.
pub(crate) fn format_thread_context(messages: &[Value], current_ts: Option<&str>, bot_id: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    for m in messages {
        let ts = m.get("ts").and_then(Value::as_str);
        if ts.is_some() && ts == current_ts || m.get("subtype").is_some_and(|s| !s.is_null()) {
            continue;
        }
        let sender = ["user", "bot_id"].iter().find_map(|k| m.get(*k).and_then(Value::as_str)).unwrap_or("unknown");
        let label = if Some(sender) == bot_id { "bot".to_string() } else { format!("<@{sender}>") };
        let text = m.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let mut text = mrkdwn::unescape(&strip_mention(text, bot_id));
        if text.chars().count() > 500 {
            text = text.chars().take(500).collect::<String>() + "…";
        }
        lines.push(format!("- {label}: {text}"));
    }
    lines
}

/// How the id of a row of buttons begins. The thread it was offered in stands
/// behind it, or nothing: a click says only on which message it was, and in a
/// direct message that is no thread and no conversation.
const BUTTONS: &str = "puni:";

/// Block Kit: the text in sections (3000 characters each) plus one row of buttons.
pub(crate) fn button_blocks(text: &str, buttons: &[Vec<String>], thread_ts: Option<&str>) -> Value {
    let mut blocks: Vec<Value> = split_message(text, SECTION_TEXT_MAX_LEN, false)
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(|p| json!({ "type": "section", "text": { "type": "mrkdwn", "text": p } }))
        .collect();
    let elements: Vec<Value> = buttons
        .iter()
        .flatten()
        .take(25)
        .map(|label| {
            let short: String = label.chars().take(75).collect();
            let id: String = label.chars().take(50).collect();
            json!({ "type": "button", "text": { "type": "plain_text", "text": short }, "value": short, "action_id": format!("btn_{id}") })
        })
        .collect();
    if !elements.is_empty() {
        blocks.push(json!({ "type": "actions", "block_id": format!("{BUTTONS}{}", thread_ts.unwrap_or("")), "elements": elements }));
    }
    Value::Array(blocks)
}

/// The conversation of a target: each thread of a channel is one of its own.
/// (Not the message: while a turn runs, the target moves on to newer ones.)
fn conversation(target: &Target) -> String {
    format!("{}:{}", target.chat_id, target.meta_str("thread_ts").unwrap_or(""))
}

/// The channel type from an id (for button clicks, which carry none).
fn infer_channel_type(chat_id: &str) -> &'static str {
    match chat_id.chars().next() {
        Some('D') => "im",
        Some('G') => "group",
        _ => "channel",
    }
}

fn looks_like_html(content_type: &str, body: &[u8]) -> bool {
    if content_type.to_ascii_lowercase().contains("text/html") {
        return true;
    }
    let head = String::from_utf8_lossy(&body[..body.len().min(256)]).trim_start().to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

fn download_failure_marker(kind: &str, name: &str, reason: &str) -> String {
    format!(
        "[{kind}: {name}: {reason}; not available to punibot. Check Slack files:read scope, reinstall the Slack app, and ensure the bot can access the file.]"
    )
}

// ---------------------------------------------------------------------------
// The driver

/// Who the bot is (from `auth.test`).
#[derive(Clone, Default)]
struct Me {
    id: String,
    name: String,
    team: String,
}

pub struct Slack {
    ctx: ChannelContext,
    cfg: Settings,
    api: Api,
    me: Mutex<Me>,
    /// `channel:ts` of handled events (Slack sends `message` and `app_mention` for one mention).
    seen: Mutex<(HashSet<String>, VecDeque<String>)>,
    /// Threads whose context was already prepended once.
    thread_context_tried: Mutex<HashSet<String>>,
    /// Resolved targets (`#name`, `@user`) → conversation id.
    targets: Mutex<HashMap<String, String>>,
    /// `channel:ts` of messages accepted since their turn started, and per
    /// `conversation` the message carrying our reaction.
    fresh: Mutex<HashSet<String>>,
    reacted: Mutex<HashMap<String, String>>,
    /// What people are called, by id (`None`: Slack does not tell).
    names: Mutex<HashMap<String, Option<String>>>,
    chats: util::InOrder,
}

enum End {
    Stopped,
    Fatal(String),
    Retry { error: String, delay: Option<Duration> },
}

fn retry(error: impl Into<String>) -> End {
    End::Retry { error: error.into(), delay: None }
}

impl Slack {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        let api = Api { http: ctx.http.clone(), base: cfg.api.clone() };
        Self {
            ctx,
            cfg,
            api,
            me: Mutex::new(Me::default()),
            seen: Mutex::new((HashSet::new(), VecDeque::new())),
            thread_context_tried: Mutex::new(HashSet::new()),
            targets: Mutex::new(HashMap::new()),
            fresh: Mutex::new(HashSet::new()),
            reacted: Mutex::new(HashMap::new()),
            names: Mutex::new(HashMap::new()),
            chats: util::InOrder::default(),
        }
    }

    fn bot_id(&self) -> Option<String> {
        Some(self.me.lock().unwrap().id.clone()).filter(|id| !id.is_empty())
    }

    async fn bot_call(&self, method: &str, params: Value, json_body: bool) -> Result<Value, SendError> {
        self.api.call(method, &self.cfg.bot_token, params, json_body).await
    }

    /// First time for this event? (dedupe by channel and timestamp)
    fn first_time(&self, key: String) -> bool {
        let mut seen = self.seen.lock().unwrap();
        if !seen.0.insert(key.clone()) {
            return false;
        }
        seen.1.push_back(key);
        if seen.1.len() > SEEN_LIMIT {
            if let Some(old) = seen.1.pop_front() {
                seen.0.remove(&old);
            }
        }
        true
    }

    async fn ws_proxy(&self) -> Option<String> {
        if !self.ctx.bool("useProxy", false) {
            return None;
        }
        self.ctx.proxy_url()
    }

    /// Hand a message to core with this message's access list as `allowFrom`.
    async fn deliver(self: &Arc<Self>, allow: Vec<String>, msg: Inbound) -> bool {
        let mut ctx = self.ctx.clone();
        ctx.section.insert("allowFrom".into(), json!(allow));
        let me: Arc<dyn Channel> = self.clone();
        ctx.receive(me, msg).await
    }

    // -- Socket Mode ------------------------------------------------------

    /// One Socket Mode connection, from connect to close.
    async fn session(self: &Arc<Self>, url: &str, stop: &mut Stop, connected: &mut bool) -> End {
        let proxy = self.ws_proxy().await;
        let mut socket = tokio::select! {
            r = ws::connect(url, proxy.as_deref(), CONNECT_TIMEOUT) => match r {
                Ok(s) => s,
                Err(e) => return retry(format!("cannot open the Slack Socket Mode WebSocket: {e}")),
            },
            _ = stop.wait() => return End::Stopped,
        };
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        let mut last_rx = Instant::now();
        loop {
            tokio::select! {
                _ = stop.wait() => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                    return End::Stopped;
                }
                _ = ping.tick() => {
                    if last_rx.elapsed() > SILENCE_LIMIT {
                        return retry("no data from Slack for 90 s");
                    }
                    if let Err(e) = socket.send(Message::Ping(Default::default())).await {
                        return retry(format!("Slack connection failed: {e}"));
                    }
                }
                frame = socket.next() => {
                    last_rx = Instant::now();
                    let text = match frame {
                        None | Some(Ok(Message::Close(_))) => return retry("Slack closed the connection"),
                        Some(Err(e)) => return retry(format!("Slack connection failed: {e}")),
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(_)) => continue,
                    };
                    let Ok(envelope) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                    // Acknowledge every envelope at once, or Slack sends it again.
                    if let Some(id) = envelope.get("envelope_id").and_then(Value::as_str) {
                        if let Err(e) = socket.send(Message::Text(json!({ "envelope_id": id }).to_string().into())).await {
                            return retry(format!("Slack connection failed: {e}"));
                        }
                    }
                    let payload = envelope.get("payload").cloned().unwrap_or(Value::Null);
                    match envelope.get("type").and_then(Value::as_str).unwrap_or("") {
                        "hello" => {
                            *connected = true;
                            let me = self.me.lock().unwrap().clone();
                            let detail = if me.team.is_empty() { format!("bot @{}", me.name) } else { format!("bot @{} in {}", me.name, me.team) };
                            self.ctx.set_connected(Some(detail));
                        }
                        "disconnect" => {
                            let reason = envelope.get("reason").and_then(Value::as_str).unwrap_or("unknown").to_string();
                            if reason == "link_disabled" {
                                return End::Fatal("Socket Mode is turned off for this Slack app (link_disabled). Turn it on in the app settings → Socket Mode.".into());
                            }
                            let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                            return End::Retry { error: format!("Slack asked to reconnect ({reason})"), delay: Some(Duration::ZERO) };
                        }
                        "events_api" => {
                            self.dispatch(payload.get("event").cloned().unwrap_or(Value::Null));
                        }
                        "interactive" => {
                            tokio::spawn(self.clone().on_interactive(payload));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // -- Inbound ----------------------------------------------------------

    /// Each conversation gets its events in the order they come in.
    fn dispatch(self: &Arc<Self>, event: Value) {
        let s = |k: &str| event.get(k).and_then(Value::as_str);
        let thread = reply_thread(&self.cfg, s("channel_type").unwrap_or(""), s("ts"), s("thread_ts"));
        let chat = format!("{}:{}", s("channel").unwrap_or(""), thread.unwrap_or_default());
        let words = strip_mention(s("text").unwrap_or(""), self.bot_id().as_deref());
        self.chats.run(&chat, &words, |place| self.clone().on_event(event, place));
    }

    async fn on_event(self: Arc<Self>, event: Value, place: util::Place) {
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        if event_type != "message" && event_type != "app_mention" {
            return;
        }
        // file_share is a user message with attachments; other subtypes
        // (bot_message, message_changed, …) are not prompts.
        if event.get("subtype").and_then(Value::as_str).is_some_and(|s| s != "file_share") {
            return;
        }
        let bot_id = self.bot_id();
        let sender = event.get("user").and_then(Value::as_str).unwrap_or("").to_string();
        let chat = event.get("channel").and_then(Value::as_str).unwrap_or("").to_string();
        if sender.is_empty() || chat.is_empty() || Some(&sender) == bot_id.as_ref() {
            return;
        }
        let text = match event.get("text") {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return,
        };
        let event_ts = event.get("ts").and_then(Value::as_str).map(str::to_string);
        if let Some(ts) = &event_ts {
            if !self.first_time(format!("{chat}:{ts}")) {
                return;
            }
        }
        let channel_type = event.get("channel_type").and_then(Value::as_str).unwrap_or("").to_string();
        let is_dm = channel_type == "im";

        let Some(allow) = allow_list(&self.cfg, &channel_type, &chat) else { return };
        let authorized = allow.iter().any(|a| a == "*" || *a == sender) || punibot_core::pairing::is_approved("slack", &sender);
        if !authorized {
            if is_dm {
                // Core answers with a pairing code.
                let msg = Inbound { sender_id: sender, chat_id: chat, is_dm: true, ..Default::default() };
                self.deliver(allow, msg).await;
            }
            return;
        }
        if !is_dm && !should_respond_in_channel(&self.cfg, event_type, text, &chat, bot_id.as_deref()) {
            return;
        }

        // (Only now: `<@U1>` that somebody has typed himself is no mention.)
        let text = mrkdwn::unescape(&strip_mention(text, bot_id.as_deref()));
        let raw_thread_ts = event.get("thread_ts").and_then(Value::as_str);
        let thread_ts = reply_thread(&self.cfg, &channel_type, event_ts.as_deref(), raw_thread_ts);
        let session_key = thread_ts.as_ref().map(|t| format!("slack:{chat}:{t}"));

        let mut media = Vec::new();
        let mut markers = Vec::new();
        for file in event.get("files").and_then(Value::as_array).into_iter().flatten() {
            let (path, marker) = self.download_file(file).await;
            media.extend(path);
            markers.push(marker);
        }
        let mut content = if text.trim_start().starts_with('/') {
            text
        } else {
            self.with_thread_context(text, &chat, thread_ts.as_deref(), raw_thread_ts, event_ts.as_deref()).await
        };
        if !markers.is_empty() {
            content = std::iter::once(content).chain(markers).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n");
        }
        if content.is_empty() && media.is_empty() {
            return;
        }
        let mark = event_ts.as_ref().map(|ts| format!("{chat}:{ts}"));
        let sender_name = if is_dm { None } else { self.name_of(&sender).await };
        let msg = Inbound {
            authorized: None,
            sender_id: sender.clone(),
            sender_name,
            chat_id: chat,
            text: content,
            media,
            is_dm,
            authorization_id: None,
            session_key,
            meta: json!({ "thread_ts": thread_ts, "ts": event_ts, "channel_type": channel_type, "sender_id": sender }),
        };
        if util::calls_off(&self.ctx, &*self, &msg, &place).await || self.command_beside(&msg, raw_thread_ts.is_some()).await || !place.goes_on() {
            return;
        }
        self.fresh.lock().unwrap().extend(mark);
        self.deliver(allow, msg).await;
    }

    /// Does what a command says that stands at the top of a channel: a message there
    /// begins a thread, which is a conversation of its own, so it is about the work
    /// that runs beside it (`util::beside`). The reply stands in a thread below it, and
    /// whoever answers there (`in_thread`) means that work as well.
    /// False: this is a message like any other.
    async fn command_beside(&self, msg: &Inbound, in_thread: bool) -> bool {
        let (Some(command), Some(own)) = (about_a_topic(&msg.text), msg.session_key.clone()) else { return false };
        let bot = Some(self.me.lock().unwrap().name.clone()).filter(|b| !b.is_empty()).unwrap_or_else(|| "PUNI".into());
        let choose = say!(
            "To choose one, write in its thread: @{bot} {command}",
            "Muốn chọn việc nào, bạn viết vào đúng luồng (thread) của việc đó: @{bot} {command}"
        );
        let beside = Beside {
            command,
            text: &msg.text,
            who: &msg.sender_id,
            group: format!("slack:{}", msg.chat_id),
            own,
            pointed: None,
            below: in_thread,
            names: self.names.lock().unwrap().iter().filter_map(|(id, name)| Some((id.clone(), name.clone()?))).collect(),
            choose,
        };
        beside.run(&self.ctx, self, Target { chat_id: msg.chat_id.clone(), meta: msg.meta.clone() }).await
    }

    /// What the others in a channel call somebody. The events carry only his id;
    /// Slack is asked once for each person (permission `users:read`).
    async fn name_of(&self, user: &str) -> Option<String> {
        if let Some(known) = self.names.lock().unwrap().get(user) {
            return known.clone();
        }
        // (A message does not wait long for a name.)
        let asked = tokio::time::timeout(Duration::from_secs(5), self.bot_call("users.info", json!({ "user": user }), false)).await;
        let name = match asked {
            Ok(Ok(v)) => ["/user/profile/display_name", "/user/profile/real_name", "/user/real_name", "/user/name"]
                .iter()
                .find_map(|p| v.pointer(p).and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()))
                .map(str::to_string),
            Ok(Err(e)) if !e.retryable => {
                eprintln!("slack: the name of {user} cannot be read: {e}");
                None
            }
            // Another time perhaps.
            _ => return None,
        };
        self.names.lock().unwrap().insert(user.to_string(), name.clone());
        name
    }

    /// A button click (Block Kit `block_actions`): its value is the message, for
    /// the conversation that has offered it.
    async fn on_interactive(self: Arc<Self>, payload: Value) {
        let value = payload.pointer("/actions/0/value").and_then(Value::as_str).unwrap_or("").to_string();
        let sender = payload.pointer("/user/id").and_then(Value::as_str).unwrap_or("").to_string();
        let chat = payload.pointer("/channel/id").and_then(Value::as_str).unwrap_or("").to_string();
        if value.is_empty() || sender.is_empty() || chat.is_empty() {
            return;
        }
        let offered = payload.pointer("/actions/0/block_id").and_then(Value::as_str).and_then(|id| id.strip_prefix(BUTTONS));
        let thread_ts = match offered {
            Some(thread) => Some(thread).filter(|t| !t.is_empty()),
            // (A message of an older PUNI.)
            None => ["/message/thread_ts", "/message/ts"].iter().find_map(|p| payload.pointer(p).and_then(Value::as_str)),
        };
        let thread_ts = thread_ts.map(str::to_string);
        let channel_type = infer_channel_type(&chat);
        let Some(allow) = allow_list(&self.cfg, channel_type, &chat) else { return };
        if !(allow.iter().any(|a| a == "*" || *a == sender) || punibot_core::pairing::is_approved("slack", &sender)) {
            return;
        }
        // (As when he writes: the payload has only the name of his account.)
        let sender_name = if channel_type == "im" { None } else { self.name_of(&sender).await };
        let msg = Inbound {
            sender_id: sender.clone(),
            sender_name,
            chat_id: chat.clone(),
            text: value,
            is_dm: channel_type == "im",
            session_key: thread_ts.as_ref().map(|t| format!("slack:{chat}:{t}")),
            meta: json!({ "thread_ts": thread_ts, "channel_type": channel_type, "sender_id": sender }),
            ..Default::default()
        };
        self.deliver(allow, msg).await;
    }

    /// Prepend the earlier messages of a thread the bot joins mid-way (once per thread).
    async fn with_thread_context(&self, text: String, chat: &str, thread_ts: Option<&str>, raw_thread_ts: Option<&str>, current_ts: Option<&str>) -> String {
        let (Some(thread_ts), Some(_)) = (thread_ts, raw_thread_ts) else { return text };
        if !self.cfg.include_thread_context || current_ts == Some(thread_ts) {
            return text;
        }
        let key = format!("{chat}:{thread_ts}");
        {
            let mut tried = self.thread_context_tried.lock().unwrap();
            if tried.contains(&key) {
                return text;
            }
            if tried.len() >= THREAD_CONTEXT_CACHE_LIMIT {
                tried.clear();
            }
            tried.insert(key.clone());
        }
        let params = json!({ "channel": chat, "ts": thread_ts, "limit": self.cfg.thread_context_limit.max(1) });
        let replies = match self.bot_call("conversations.replies", params, false).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("slack: thread context unavailable for {key}: {e}");
                return text;
            }
        };
        let messages = replies.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        let lines = format_thread_context(&messages, current_ts, self.bot_id().as_deref());
        if lines.is_empty() {
            return text;
        }
        format!("Slack thread context before this mention:\n{}\n\nCurrent message:\n{text}", lines.join("\n"))
    }

    /// Whether the bot token may be sent to this URL (Slack hosts or the API host).
    fn trusted_file_url(&self, url: &str) -> bool {
        let host = |u: &str| reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase));
        match host(url) {
            Some(h) => h == "slack.com" || h.ends_with(".slack.com") || host(&self.cfg.api).as_deref() == Some(h.as_str()),
            None => false,
        }
    }

    /// Download a shared file with the bot token; returns the path and a marker.
    async fn download_file(&self, file: &Value) -> (Option<PathBuf>, String) {
        let s = |k: &str| file.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
        let id = s("id").unwrap_or("file");
        let name = s("name").or(s("title")).or(s("id")).unwrap_or("slack-file");
        let kind = if s("mimetype").unwrap_or("").starts_with("image/") { "image" } else { "file" };
        let Some(url) = s("url_private_download").or(s("url_private")) else {
            return (None, download_failure_marker(kind, name, "missing download url"));
        };
        if !self.trusted_file_url(url) {
            return (None, download_failure_marker(kind, name, "not a Slack file URL"));
        }
        match self.fetch_file(url).await {
            Ok(data) => match util::save_bytes(&self.ctx.media_dir(), &format!("{id}_{name}"), &data) {
                Ok(path) => (Some(path), format!("[{kind}: {name}]")),
                Err(e) => {
                    eprintln!("slack: cannot save file {id}: {e}");
                    (None, download_failure_marker(kind, name, "download failed"))
                }
            },
            Err(e) => {
                eprintln!("slack: file {id} not downloaded: {e}");
                (None, download_failure_marker(kind, name, "download failed"))
            }
        }
    }

    async fn fetch_file(&self, url: &str) -> Result<Vec<u8>, String> {
        let mut resp = self.ctx.http.get(url).bearer_auth(&self.cfg.bot_token).timeout(Duration::from_secs(30)).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let mut data = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            data.extend_from_slice(&chunk);
            if data.len() as u64 > MAX_DOWNLOAD_BYTES {
                return Err("file is larger than 50 MB".into());
            }
        }
        if looks_like_html(&content_type, &data) {
            return Err("Slack returned HTML instead of the file".into());
        }
        Ok(data)
    }

    // -- Outbound ---------------------------------------------------------

    /// Turn a target (`C123`, `<#C1|x>`, `<@U1>`, `U1`, `#name`, `@name`)
    /// into a conversation id; users get their DM channel.
    async fn resolve_target(&self, target: &str) -> Result<String, SendError> {
        static CHANNEL_REF: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        static USER_REF: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        static ID: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let target = target.trim();
        if target.is_empty() {
            return Err(SendError::fatal("Slack target is empty"));
        }
        let channel_ref = CHANNEL_REF.get_or_init(|| Regex::new(r"^<#([A-Z0-9]+)(?:\|[^>]+)?>$").expect("regex"));
        let user_ref = USER_REF.get_or_init(|| Regex::new(r"^<@([A-Z0-9]+)(?:\|[^>]+)?>$").expect("regex"));
        let id = ID.get_or_init(|| Regex::new(r"^[CDGUW][A-Z0-9]{2,}$").expect("regex"));
        if let Some(c) = channel_ref.captures(target) {
            return Ok(c[1].to_string());
        }
        if let Some(c) = user_ref.captures(target) {
            return self.open_dm(&c[1]).await;
        }
        if id.is_match(target) {
            return if target.starts_with(['U', 'W']) { self.open_dm(target).await } else { Ok(target.to_string()) };
        }
        if let Some(cached) = self.targets.lock().unwrap().get(target) {
            return Ok(cached.clone());
        }
        let name = target.trim_start_matches(['#', '@']).to_lowercase();
        let found = if target.starts_with('@') {
            self.find_user(&name).await?
        } else if target.starts_with('#') {
            self.find_channel(&name).await?
        } else {
            match self.find_channel(&name).await? {
                Some(c) => Some(c),
                None => self.find_user(&name).await?,
            }
        };
        let Some(found) = found else {
            return Err(SendError::fatal(format!("Slack target '{target}' was not found. Use a joined channel like '#general', '@name', or a channel/DM id.")));
        };
        self.targets.lock().unwrap().insert(target.to_string(), found.clone());
        Ok(found)
    }

    async fn open_dm(&self, user: &str) -> Result<String, SendError> {
        let v = self.bot_call("conversations.open", json!({ "users": user }), true).await?;
        v.pointer("/channel/id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| SendError::fatal(format!("Slack DM with '{user}' could not be opened")))
    }

    /// Walk a paged list method until `pick` finds something.
    async fn find_paged(&self, method: &str, mut params: Value, key: &str, pick: impl Fn(&Value) -> Option<String>) -> Result<Option<String>, SendError> {
        for _ in 0..50 {
            let page = self.bot_call(method, params.clone(), false).await?;
            if let Some(found) = page.get(key).and_then(Value::as_array).into_iter().flatten().find_map(&pick) {
                return Ok(Some(found));
            }
            let cursor = page.pointer("/response_metadata/next_cursor").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if cursor.is_empty() {
                break;
            }
            params["cursor"] = json!(cursor);
        }
        Ok(None)
    }

    async fn find_channel(&self, name: &str) -> Result<Option<String>, SendError> {
        let params = json!({ "types": "public_channel,private_channel", "exclude_archived": true, "limit": 200 });
        self.find_paged("conversations.list", params, "channels", |c| {
            let n = c.get("name").and_then(Value::as_str)?.trim_start_matches('#').to_lowercase();
            (n == name).then(|| c.get("id").and_then(Value::as_str).map(str::to_string)).flatten()
        })
        .await
    }

    async fn find_user(&self, handle: &str) -> Result<Option<String>, SendError> {
        let user = self
            .find_paged("users.list", json!({ "limit": 200 }), "members", |m| {
                let p = &m["profile"];
                let names = [&m["name"], &p["display_name"], &p["display_name_normalized"], &p["real_name"], &p["real_name_normalized"]];
                let hit = names.iter().filter_map(|v| v.as_str()).any(|n| n.trim().trim_start_matches(['#', '@']).to_lowercase() == handle);
                hit.then(|| m.get("id").and_then(Value::as_str).map(str::to_string)).flatten()
            })
            .await?;
        match user {
            Some(u) => Ok(Some(self.open_dm(&u).await?)),
            None => Ok(None),
        }
    }

    /// Upload a file: get an upload URL, send the bytes, then share it.
    async fn upload_file(&self, channel: &str, path: &Path, thread_ts: Option<&str>) -> Result<(), SendError> {
        let data = tokio::fs::read(path).await.map_err(|e| SendError::fatal(format!("cannot read {}: {e}", path.display())))?;
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let slot = self.bot_call("files.getUploadURLExternal", json!({ "filename": name, "length": data.len() }), false).await?;
        let (Some(url), Some(file_id)) = (slot.get("upload_url").and_then(Value::as_str), slot.get("file_id").and_then(Value::as_str)) else {
            return Err(SendError::fatal("Slack gave no upload URL"));
        };
        let part = reqwest::multipart::Part::bytes(data).file_name(name.clone()).mime_str(util::mime_for(path)).map_err(|e| SendError::fatal(e.to_string()))?;
        let resp = self.ctx.http.post(url).multipart(reqwest::multipart::Form::new().part("file", part)).timeout(Duration::from_secs(120)).send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(SendError::from_status(status, format!("Slack file upload: HTTP {status}")));
        }
        let mut params = json!({ "files": [{ "id": file_id, "title": name }], "channel_id": channel });
        if let Some(t) = thread_ts {
            params["thread_ts"] = json!(t);
        }
        self.bot_call("files.completeUploadExternal", params, false).await.map(|_| ())
    }
}

#[async_trait]
impl Channel for Slack {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        // Who the bot is: needed to skip its own messages and find mentions.
        let mut failures = 0u32;
        loop {
            match self.bot_call("auth.test", json!({}), false).await {
                Ok(v) => {
                    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    *self.me.lock().unwrap() = Me { id: s("user_id"), name: s("user"), team: s("team") };
                    break;
                }
                Err(e) if !e.retryable => return Err(format!("Slack rejected the bot token: {e}")),
                Err(e) => {
                    self.ctx.set_reconnecting(&e.message);
                    if !stop.sleep(util::backoff(failures)).await {
                        return Ok(());
                    }
                    failures += 1;
                }
            }
        }
        failures = 0;
        loop {
            let end = match self.api.call("apps.connections.open", &self.cfg.app_token, json!({}), false).await {
                Ok(v) => match v.get("url").and_then(Value::as_str) {
                    Some(url) => {
                        let mut connected = false;
                        let end = self.session(url, &mut stop, &mut connected).await;
                        if connected {
                            failures = 0;
                        }
                        end
                    }
                    None => retry("Slack gave no Socket Mode URL"),
                },
                Err(e) if !e.retryable => {
                    return Err(format!(
                        "Slack rejected the app token: {e}. Use an app-level token (xapp-…) with the connections:write scope and turn on Socket Mode."
                    ))
                }
                Err(e) => End::Retry { error: e.message, delay: e.retry_after },
            };
            match end {
                End::Stopped => return Ok(()),
                End::Fatal(e) => return Err(e),
                End::Retry { error, delay } => {
                    eprintln!("slack: {error}; reconnecting");
                    self.ctx.set_reconnecting(&error);
                    let wait = delay.unwrap_or_else(|| util::backoff(failures));
                    failures += 1;
                    if !stop.sleep(wait).await {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let target = &msg.target;
        let channel = self.resolve_target(&target.chat_id).await?;
        // The thread only makes sense in the conversation it belongs to.
        let thread_ts = target.meta_str("thread_ts").filter(|_| channel == target.chat_id);
        let skip_text = msg.kind == OutKind::Progress && msg.text.trim().is_empty();
        let said = !skip_text && (!msg.text.trim().is_empty() || msg.media.is_empty());
        let mut parts = util::Parts::new();
        if said {
            let converted = mrkdwn::to_mrkdwn(&msg.text);
            let body = if converted.trim().is_empty() { " ".to_string() } else { converted };
            let pieces = split_message(&body, MAX_MESSAGE_LEN, false);
            let last = pieces.len().saturating_sub(1);
            for (i, piece) in pieces.iter().enumerate() {
                let mut params = json!({ "channel": channel, "text": piece });
                if let Some(t) = thread_ts {
                    params["thread_ts"] = json!(t);
                }
                if i == last && !msg.buttons.is_empty() {
                    params["blocks"] = button_blocks(piece, &msg.buttons, thread_ts);
                }
                while parts.piece(piece, self.bot_call("chat.postMessage", params.clone(), true).await.map(|_| ())).await? {}
            }
        }
        for path in &msg.media {
            // (Tried once: Slack cannot tell a file that comes a second time.)
            match self.upload_file(&channel, path, thread_ts).await {
                Ok(()) => parts.brought(),
                Err(e) => {
                    let hint = if e.message.ends_with("missing_scope") { ": the Slack app has no permission files:write" } else { "" };
                    parts.leave_out(path, format!("{e}{hint}"));
                }
            }
        }
        parts.end()
    }

    /// `@lan` and `U0123` answer in the direct chat with that person. In a channel
    /// an answer stands in a thread, which brings along what it answers
    /// (`with_thread_context`), and only a click comes back to the channel itself.
    async fn chat_of(&self, to: &str, buttons: bool) -> Option<String> {
        let chat = util::patiently(|| self.resolve_target(to)).await.ok()?;
        (buttons || !self.cfg.reply_in_thread || infer_channel_type(&chat) == "im").then_some(chat)
    }

    async fn turn_started(&self, target: &Target) {
        let Some(ts) = target.meta_str("ts") else { return };
        if !self.fresh.lock().unwrap().remove(&format!("{}:{ts}", target.chat_id)) || self.cfg.react_emoji.is_empty() {
            return;
        }
        let params = json!({ "channel": target.chat_id, "name": self.cfg.react_emoji, "timestamp": ts });
        if let Err(e) = self.bot_call("reactions.add", params, true).await {
            eprintln!("slack: reaction failed: {e}");
        }
        self.reacted.lock().unwrap().insert(conversation(target), ts.to_string());
    }

    async fn turn_finished(&self, target: &Target) {
        let Some(ts) = self.reacted.lock().unwrap().remove(&conversation(target)) else { return };
        let params = |name: &str| json!({ "channel": target.chat_id, "name": name, "timestamp": ts });
        let _ = self.bot_call("reactions.remove", params(&self.cfg.react_emoji), true).await;
        if !self.cfg.done_emoji.is_empty() {
            let _ = self.bot_call("reactions.add", params(&self.cfg.done_emoji), true).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Settings {
        Settings {
            reply_in_thread: true,
            group_policy: "mention".into(),
            dm_enabled: true,
            dm_policy: "open".into(),
            include_thread_context: true,
            thread_context_limit: 20,
            ..Default::default()
        }
    }

    /// `mention` is no such word, written down or not.
    #[test]
    fn strangers_are_let_in_only_by_the_owners_word() {
        let mut c = Settings { group_policy: "mention".into(), dm_enabled: true, dm_policy: "allowlist".into(), ..Default::default() };
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec![]));
        assert_eq!(allow_list(&c, "channel", "C1"), Some(vec![]));
        c.allow_from = vec!["U1".into()];
        assert_eq!(allow_list(&c, "channel", "C1"), Some(vec!["U1".to_string()]));
        c.allow_from = vec!["*".into()];
        assert_eq!(allow_list(&c, "channel", "C1"), Some(vec!["*".to_string()]));
        c.allow_from.clear();
        c.group_policy = "open".into();
        assert_eq!(allow_list(&c, "channel", "C1"), Some(vec!["*".to_string()]));
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec![]));
        c.dm_policy = "open".into();
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec!["*".to_string()]));
        // `allowFrom` still limits who that is.
        c.allow_from = vec!["U1".into()];
        assert_eq!(allow_list(&c, "channel", "C1"), Some(vec!["U1".to_string()]));
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec!["U1".to_string()]));
    }

    #[test]
    fn dm_policy() {
        let mut c = cfg();
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec!["*".to_string()]));
        c.allow_from = vec!["U1".into()];
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec!["U1".to_string()]));
        c.dm_policy = "allowlist".into();
        c.dm_allow_from = vec!["U2".into()];
        assert_eq!(allow_list(&c, "im", "D1"), Some(vec!["U2".to_string(), "U1".to_string()]));
        c.dm_enabled = false;
        assert_eq!(allow_list(&c, "im", "D1"), None);
    }

    #[test]
    fn group_policies() {
        let mut c = cfg();
        let bot = Some("UBOT");
        assert!(should_respond_in_channel(&c, "app_mention", "<@UBOT> hi", "C123", bot));
        assert!(should_respond_in_channel(&c, "message", "<@UBOT> hi", "C999", bot));
        assert!(!should_respond_in_channel(&c, "message", "no mention here", "C123", bot));
        c.group_policy = "open".into();
        assert!(should_respond_in_channel(&c, "message", "anything", "C123", bot));
        c.group_policy = "allowlist".into();
        c.group_allow_from = vec!["C_OK".into()];
        assert!(should_respond_in_channel(&c, "message", "anything", "C_OK", bot));
        assert!(!should_respond_in_channel(&c, "app_mention", "<@UBOT> hi", "C_NOPE", bot));
        assert_eq!(allow_list(&c, "channel", "C_NOPE"), None);
        assert_eq!(allow_list(&c, "channel", "C_OK"), Some(vec!["*".to_string()]));
        c.group_require_mention = true;
        assert!(should_respond_in_channel(&c, "app_mention", "<@UBOT> hi", "C_OK", bot));
        assert!(should_respond_in_channel(&c, "message", "<@UBOT> hi", "C_OK", bot));
        assert!(!should_respond_in_channel(&c, "message", "just chatting", "C_OK", bot));
    }

    #[test]
    fn mentions_and_threads() {
        assert_eq!(strip_mention("<@UBOT> /restart", Some("UBOT")), "/restart");
        assert_eq!(strip_mention("hi <@UBOT>  there", Some("UBOT")), "hi there");
        assert_eq!(strip_mention("<@UBOT> hi", None), "<@UBOT> hi");
        let mut c = cfg();
        assert_eq!(reply_thread(&c, "channel", Some("1.1"), None), Some("1.1".into()));
        assert_eq!(reply_thread(&c, "im", Some("1.1"), None), None);
        assert_eq!(reply_thread(&c, "im", Some("1.2"), Some("1.1")), Some("1.1".into()));
        c.reply_in_thread = false;
        assert_eq!(reply_thread(&c, "channel", Some("1.1"), None), None);
    }

    #[test]
    fn thread_context_lines() {
        let messages = vec![
            json!({ "ts": "111.000", "user": "UROOT", "text": "drink water" }),
            json!({ "ts": "112.000", "user": "U2", "text": "good idea" }),
            json!({ "ts": "112.200", "subtype": "channel_join", "user": "U9", "text": "joined" }),
            json!({ "ts": "112.500", "user": "UBOT", "text": "I'll remind you." }),
            json!({ "ts": "113.000", "user": "U3", "text": "<@UBOT> what did you see?" }),
        ];
        let lines = format_thread_context(&messages, Some("113.000"), Some("UBOT"));
        assert_eq!(lines, vec!["- <@UROOT>: drink water", "- <@U2>: good idea", "- bot: I'll remind you."]);
        let long = vec![json!({ "ts": "1", "user": "U1", "text": "x".repeat(600) })];
        assert!(format_thread_context(&long, None, None)[0].ends_with('…'));
        let code = vec![json!({ "ts": "1", "user": "U1", "text": "a &lt; b &amp;&amp; c" })];
        assert_eq!(format_thread_context(&code, None, None), ["- <@U1>: a < b && c"]);
    }

    #[test]
    fn buttons_go_on_the_last_section() {
        let rows: [Vec<String>; 1] = [vec!["Yes".into(), "No".into()]];
        let blocks = button_blocks(&"a".repeat(3500), &rows, Some("1700.1"));
        let blocks = blocks.as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[2]["type"], "actions");
        assert_eq!(blocks[2]["elements"][1]["value"], "No");
        assert_eq!(blocks[2]["elements"][0]["action_id"], "btn_Yes");
        assert_eq!(blocks[2]["block_id"], "puni:1700.1");
        assert_eq!(button_blocks("Now?", &rows, None)[1]["block_id"], "puni:");
    }

    #[test]
    fn html_downloads_are_rejected() {
        assert!(looks_like_html("text/html; charset=utf-8", b"whatever"));
        assert!(looks_like_html("application/octet-stream", b"  <!DOCTYPE html><html>"));
        assert!(!looks_like_html("text/markdown", b"# Guide\n"));
        let marker = download_failure_marker("image", "a.png", "download failed");
        assert!(marker.contains("files:read") && marker.contains("reinstall the Slack app"));
    }

    #[test]
    fn channel_types_from_ids() {
        assert_eq!(infer_channel_type("D123"), "im");
        assert_eq!(infer_channel_type("G123"), "group");
        assert_eq!(infer_channel_type("C123"), "channel");
    }
}
