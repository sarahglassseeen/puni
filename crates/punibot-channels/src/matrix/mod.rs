//! Matrix over the Client-Server API (port of nanobot's
//! `channels/matrix/runtime.py` + `validation.py`), without end-to-end
//! encryption.
//!
//! - Login with `password` (the access token and device id are kept in
//!   `<data>/matrix/<user>.json` and reused, so restarts do not create new
//!   devices) or with `accessToken` + `deviceId`.
//! - `/sync` long-poll loop; the `since` token is kept in the same file.
//!   The first sync of a new account only reads room state; after a
//!   restart, events older than the start are skipped (as nanobot does), but
//!   not those that were still on their way to PUNI (`waiting` in that file).
//! - Invites are joined when the inviter is allowed (or the invite is a
//!   direct chat, so a stranger can get a pairing code).
//! - Rooms with at most two members are DMs. Other rooms follow
//!   `groupPolicy` / `groupPolicyOverrides`: `open`, `mention`,
//!   `allowlist` (`groupAllowFrom` room ids) or `listen` (answer mentions,
//!   keep other messages as context). Senders always go through core's
//!   `allowFrom` + pairing.
//! - Outbound: `m.text` with an HTML `formatted_body`, replies
//!   (`replyToMessage`) and threads, files uploaded to the media repo,
//!   typing notifications while a turn runs, streaming by `m.replace` edits.

mod markdown;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use punibot_core::channels::text::{is_bare_command, split_message, with_quote};
use punibot_core::channels::{async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, Outbound, SendError, Stop, Target};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::util;

pub use markdown::to_html as markdown_to_html;

const HTML_FORMAT: &str = "org.matrix.custom.html";
const TYPING_TIMEOUT_MS: u64 = 30_000;
const TYPING_KEEPALIVE: Duration = Duration::from_secs(20);
const SYNC_TIMEOUT_MS: u64 = 30_000;
/// Split long answers so one event stays well under the 64 KiB event limit
/// (the HTML copy roughly doubles it).
const CHUNK_CHARS: usize = 8000;
const LISTEN_MAX_MESSAGES: usize = 30;
const LISTEN_MAX_CHARS: usize = 6000;
const LISTEN_LINE_MAX_CHARS: usize = 500;
/// A message that did not get to PUNI before it was closed is good for a week.
const WAITS_MS: i64 = 7 * 24 * 3600 * 1000;

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "matrix"
    }
    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        Ok(Arc::new(Matrix::new(ctx)?))
    }
    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let m = Matrix::new(ctx.clone())?;
        m.login(false).await.map_err(|e| format!("Matrix login failed: {e}"))?;
        let who = m.api(Method::GET, "/account/whoami", None).await.map_err(|e| e.to_string())?;
        let user = who["user_id"].as_str().unwrap_or(&m.cfg.user_id).to_string();
        let device = who["device_id"].as_str().map(str::to_string).unwrap_or_else(|| m.auth.lock().unwrap().1.clone());
        let mut out = format!("user {user} (device {device})");
        if m.cfg.e2ee {
            out.push_str("; end-to-end encryption is not supported");
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Config

#[derive(Debug, Clone)]
struct Cfg {
    homeserver: String,
    user_id: String,
    password: String,
    access_token: String,
    device_id: String,
    e2ee: bool,
    max_media_bytes: u64,
    group_policy: String,
    overrides: HashMap<String, String>,
    group_allow: Vec<String>,
    allow_room_mentions: bool,
    reply_to_message: bool,
    streaming: bool,
}

impl Cfg {
    fn from_ctx(ctx: &ChannelContext) -> Result<(Self, usize), String> {
        let mut homeserver = ctx.str_or("homeserver", "https://matrix.org").trim_end_matches('/').to_string();
        if !homeserver.contains("://") {
            homeserver = format!("https://{homeserver}");
        }
        let user_id = ctx.str("userId");
        if user_id.is_empty() {
            return Err("Matrix needs userId (e.g. @punibot:matrix.org).".into());
        }
        if !user_id.starts_with('@') || !user_id.contains(':') {
            return Err(format!("Matrix userId '{user_id}' must look like @name:server."));
        }
        let (password, access_token, device_id) = (ctx.str("password"), ctx.str("accessToken"), ctx.str("deviceId"));
        if password.is_empty() && access_token.is_empty() {
            return Err("Add a password, or an access token with its device ID.".into());
        }
        if password.is_empty() && device_id.is_empty() {
            return Err("A device ID is required with an access token.".into());
        }
        let overrides = match ctx.value("groupPolicyOverrides") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let overrides = overrides
            .as_object()
            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.trim().to_lowercase()))).collect())
            .unwrap_or_default();
        let cfg = Self {
            homeserver,
            user_id,
            password,
            access_token,
            device_id,
            e2ee: ctx.bool("e2eeEnabled", false),
            max_media_bytes: ctx.int("maxMediaBytes", 20 * 1024 * 1024).max(0) as u64,
            group_policy: ctx.str_or("groupPolicy", "open").to_lowercase(),
            overrides,
            group_allow: ctx.list("groupAllowFrom"),
            allow_room_mentions: ctx.bool("allowRoomMentions", false),
            reply_to_message: ctx.bool("replyToMessage", true),
            streaming: ctx.bool("streaming", false),
        };
        Ok((cfg, ctx.int("maxConcurrentMediaDownloads", 2).clamp(1, 16) as usize))
    }

    fn policy_for(&self, room_id: &str) -> &str {
        self.overrides.get(room_id).map(String::as_str).unwrap_or(&self.group_policy)
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (policy, mentions, content building)

/// Whether a (non-DM) room message gets an answer under `policy`.
fn room_accepts(policy: &str, room_id: &str, group_allow: &[String], mentioned: bool) -> bool {
    match policy {
        "open" => true,
        "allowlist" => group_allow.iter().any(|r| r == room_id),
        "mention" | "listen" => mentioned,
        _ => false,
    }
}

fn contains_name(hay: &str, name: &str) -> bool {
    let (hay, name) = (hay.to_lowercase(), name.to_lowercase());
    let mut from = 0;
    while let Some(i) = hay[from..].find(&name).map(|i| i + from) {
        let end = i + name.len();
        let before = hay[..i].chars().next_back();
        let after = hay[end..].chars().next();
        if !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric) {
            return true;
        }
        from = end;
    }
    false
}

/// `m.mentions` (user id, or `@room` with `allowRoomMentions`). Messages
/// from clients that do not send `m.mentions` are checked for the user id,
/// a matrix.to pill or the display name.
fn is_mentioned(content: &Value, user_id: &str, display_name: &str, allow_room: bool) -> bool {
    if let Some(m) = content.get("m.mentions").and_then(Value::as_object) {
        if m.get("user_ids").and_then(Value::as_array).is_some_and(|ids| ids.iter().any(|u| u.as_str() == Some(user_id))) {
            return true;
        }
        return allow_room && m.get("room").and_then(Value::as_bool) == Some(true);
    }
    let body = content["body"].as_str().unwrap_or("");
    let html = content["formatted_body"].as_str().unwrap_or("");
    body.contains(user_id)
        || html.contains(&format!("matrix.to/#/{user_id}"))
        || html.contains(&format!("matrix.to/#/{}", urlencoding::encode(user_id)))
        || (!display_name.is_empty() && contains_name(body, display_name))
}

/// Drop the bot's user id anywhere and its display name at the start
/// ("Punibot: hi" → "hi").
fn strip_mention(text: &str, user_id: &str, display_name: &str) -> String {
    let t = text.replace(user_id, "");
    let mut t = t.trim_start();
    if !display_name.is_empty() {
        if let Some(head) = t.get(..display_name.len()) {
            let rest = &t[display_name.len()..];
            if head.eq_ignore_ascii_case(display_name) && !rest.starts_with(char::is_alphanumeric) {
                t = rest.trim_start_matches([':', ',']);
            }
        }
    }
    t.trim_start_matches([':', ',']).trim().to_string()
}

/// Remove the `> <@user> quoted` fallback that older clients put in replies.
fn strip_reply_fallback(body: &str) -> String {
    if !body.starts_with("> ") {
        return body.to_string();
    }
    let mut lines = body.lines().skip_while(|l| l.starts_with('>'));
    let rest: Vec<&str> = lines.by_ref().collect();
    let rest = rest.join("\n");
    rest.trim_start_matches('\n').to_string()
}

fn thread_root(content: &Value) -> Option<String> {
    let r = &content["m.relates_to"];
    (r["rel_type"].as_str() == Some("m.thread")).then(|| r["event_id"].as_str().map(str::to_string)).flatten().filter(|s| !s.is_empty())
}

/// The event this message replies to (not the fallback reply of a thread).
fn reply_target(content: &Value) -> Option<String> {
    let r = &content["m.relates_to"];
    if r["rel_type"].as_str() == Some("m.thread") && r["is_falling_back"].as_bool() == Some(true) {
        return None;
    }
    r["m.in_reply_to"]["event_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// `m.relates_to` for a reply: the thread when the message came from one,
/// otherwise a reply to it (`replyToMessage`).
fn relates_to(meta: &Value, reply_to_message: bool) -> Option<Value> {
    let s = |k: &str| meta.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(root) = s("thread_root_event_id") {
        if let Some(reply) = s("thread_reply_to_event_id").or(s("event_id")) {
            return Some(json!({ "rel_type": "m.thread", "event_id": root, "m.in_reply_to": { "event_id": reply }, "is_falling_back": true }));
        }
    }
    if !reply_to_message {
        return None;
    }
    let id = s("message_id").or(s("event_id"))?;
    Some(json!({ "m.in_reply_to": { "event_id": id } }))
}

fn is_thread(rel: Option<&Value>) -> bool {
    rel.is_some_and(|r| r["rel_type"].as_str() == Some("m.thread"))
}

/// An `m.text` event; with `replace` an edit (`m.replace`) of that event.
fn text_content(text: &str, replace: Option<&str>, relates: Option<&Value>) -> Value {
    let html = markdown::to_html(text);
    let mut c = json!({ "msgtype": "m.text", "body": text, "m.mentions": {} });
    if let Some(h) = &html {
        c["format"] = json!(HTML_FORMAT);
        c["formatted_body"] = json!(h);
    }
    if let Some(id) = replace {
        let mut new = c.clone();
        c["body"] = json!(format!("* {text}"));
        if let Some(h) = &html {
            c["formatted_body"] = json!(format!("* {h}"));
        }
        new.as_object_mut().map(|o| o.remove("m.relates_to"));
        c["m.new_content"] = new;
        c["m.relates_to"] = json!({ "rel_type": "m.replace", "event_id": id });
    } else if let Some(r) = relates {
        c["m.relates_to"] = r.clone();
    }
    c
}

fn buttons_as_text(text: &str, buttons: &[Vec<String>]) -> String {
    if buttons.is_empty() {
        return text.to_string();
    }
    let rows: Vec<String> = buttons.iter().map(|r| r.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")).collect();
    format!("{}\n\n{}", text.trim_end(), rows.join("\n"))
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    Some(match mime.split(';').next().unwrap_or("").trim() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/webm" => "webm",
        "video/mp4" => "mp4",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => return None,
    })
}

fn msgtype_for_mime(mime: &str) -> &'static str {
    match mime.split('/').next() {
        Some("image") => "m.image",
        Some("audio") => "m.audio",
        Some("video") => "m.video",
        _ => "m.file",
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ---------------------------------------------------------------------------
// Saved session (`<data>/matrix/<user>.json`)

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    homeserver: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    next_batch: String,
    /// What came before `next_batch` and has not gone on to PUNI yet: room and event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    waiting: Vec<(String, Value)>,
}

fn saved_path(user_id: &str) -> PathBuf {
    let safe: String = user_id.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    punibot_core::config::data_dir().join("matrix").join(format!("{safe}.json"))
}

impl Saved {
    fn load(cfg: &Cfg) -> Saved {
        let raw = std::fs::read_to_string(saved_path(&cfg.user_id)).unwrap_or_default();
        let s: Saved = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
        if s.user_id == cfg.user_id && s.homeserver == cfg.homeserver {
            s
        } else {
            Saved { user_id: cfg.user_id.clone(), homeserver: cfg.homeserver.clone(), ..Default::default() }
        }
    }
    /// The file is replaced in one go: half of it would be a lost sign-in.
    fn update(cfg: &Cfg, f: impl FnOnce(&mut Saved)) {
        // (Messages of several rooms are done at the same time, and Settings may check
        // the sign-in just then.)
        static TURN: Mutex<()> = Mutex::new(());
        let _turn = TURN.lock().unwrap();
        let before = Saved::load(cfg);
        let mut s = before.clone();
        f(&mut s);
        if s == before {
            return;
        }
        let path = saved_path(&cfg.user_id);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(raw) = serde_json::to_string_pretty(&s) {
            let tmp = path.with_extension("json.tmp");
            if let Err(e) = std::fs::write(&tmp, raw).and_then(|_| std::fs::rename(&tmp, &path)) {
                eprintln!("matrix: cannot save {}: {e}", path.display());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP errors

#[derive(Debug, Clone)]
struct ApiError {
    /// 0 for network errors.
    status: u16,
    errcode: String,
    message: String,
    retry_after: Option<Duration>,
}

impl ApiError {
    fn net(e: impl std::fmt::Display) -> Self {
        Self { status: 0, errcode: String::new(), message: e.to_string(), retry_after: None }
    }
    fn is_auth(&self) -> bool {
        self.status == 401 || matches!(self.errcode.as_str(), "M_UNKNOWN_TOKEN" | "M_MISSING_TOKEN" | "M_UNAUTHORIZED")
    }
    /// Client errors other than rate limits and timeouts will not go away by retrying.
    fn is_fatal(&self) -> bool {
        (400..500).contains(&self.status) && !matches!(self.status, 408 | 429)
    }
    fn to_send(&self) -> SendError {
        let mut e = if self.status == 0 { SendError::retry(self.to_string()) } else { SendError::from_status(self.status, self.to_string()) };
        e.retry_after = self.retry_after;
        e
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.status, self.errcode.is_empty()) {
            (0, _) => write!(f, "{}", self.message),
            (s, true) => write!(f, "HTTP {s}: {}", self.message),
            (s, false) => write!(f, "HTTP {s} {}: {}", self.errcode, self.message),
        }
    }
}

// ---------------------------------------------------------------------------
// Driver

#[derive(Default)]
struct Room {
    /// user id -> (membership, display name)
    members: HashMap<String, (String, String)>,
    joined: Option<u64>,
    invited: Option<u64>,
    name: String,
}

impl Room {
    fn apply_state(&mut self, ev: &Value) {
        let c = &ev["content"];
        match ev["type"].as_str().unwrap_or("") {
            "m.room.member" => {
                if let Some(uid) = ev["state_key"].as_str() {
                    let membership = c["membership"].as_str().unwrap_or("leave").to_string();
                    let name = c["displayname"].as_str().unwrap_or("").to_string();
                    self.members.insert(uid.to_string(), (membership, name));
                    // Counts from an older summary are stale now.
                    self.joined = None;
                    self.invited = None;
                }
            }
            "m.room.name" => self.name = c["name"].as_str().unwrap_or("").to_string(),
            _ => {}
        }
    }
    fn member_count(&self) -> u64 {
        match self.joined {
            Some(j) => j + self.invited.unwrap_or(0),
            None => self.members.values().filter(|(m, _)| m == "join" || m == "invite").count() as u64,
        }
    }
    fn display_name(&self, user_id: &str) -> Option<String> {
        self.members.get(user_id).map(|(_, n)| n.clone()).filter(|n| !n.is_empty())
    }
}

pub struct Matrix {
    ctx: ChannelContext,
    cfg: Cfg,
    /// (access token, device id)
    auth: Mutex<(String, String)>,
    display_name: Mutex<String>,
    rooms: Mutex<HashMap<String, Room>>,
    /// stream key -> events shown so far: (event id, text)
    streams: Mutex<HashMap<String, Vec<(String, String)>>>,
    typing: Mutex<HashMap<String, JoinHandle<()>>>,
    /// room -> (unaddressed messages, how many were dropped)
    listen: Mutex<HashMap<String, (VecDeque<String>, usize)>>,
    e2ee_noticed: Mutex<HashSet<String>>,
    chains: Mutex<HashMap<String, JoinHandle<()>>>,
    /// Messages in `chains` that have not gone on to PUNI yet: (room, event)
    waiting: Mutex<Vec<(String, Value)>>,
    media_slots: tokio::sync::Semaphore,
    upload_limit: tokio::sync::OnceCell<Option<u64>>,
    alive: Arc<AtomicBool>,
}

/// Marks the driver stopped when `run` returns (ends typing keepalives).
struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Matrix {
    fn new(ctx: ChannelContext) -> Result<Self, String> {
        let (cfg, slots) = Cfg::from_ctx(&ctx)?;
        Ok(Self {
            ctx,
            cfg,
            auth: Mutex::new(Default::default()),
            display_name: Mutex::new(String::new()),
            rooms: Default::default(),
            streams: Default::default(),
            typing: Default::default(),
            listen: Default::default(),
            e2ee_noticed: Default::default(),
            chains: Default::default(),
            waiting: Default::default(),
            media_slots: tokio::sync::Semaphore::new(slots),
            upload_limit: tokio::sync::OnceCell::new(),
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    fn token(&self) -> String {
        self.auth.lock().unwrap().0.clone()
    }

    fn cs(&self, path: &str) -> String {
        format!("{}/_matrix/client/v3{path}", self.cfg.homeserver)
    }

    /// One request; 429 answers are retried after `retry_after_ms` (short waits only).
    async fn request(&self, method: Method, url: &str, body: Option<&Value>, timeout: Duration) -> Result<Value, ApiError> {
        let mut attempt = 0;
        loop {
            let mut req = self.ctx.http.request(method.clone(), url).timeout(timeout);
            let token = self.token();
            if !token.is_empty() {
                req = req.bearer_auth(token);
            }
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req.send().await.map_err(ApiError::net)?;
            let status = resp.status().as_u16();
            let header = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok());
            let text = resp.text().await.map_err(ApiError::net)?;
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if status < 400 {
                return Ok(v);
            }
            let retry_after = v["retry_after_ms"].as_u64().map(Duration::from_millis).or(header.map(Duration::from_secs));
            let err = ApiError {
                status,
                errcode: v["errcode"].as_str().unwrap_or("").to_string(),
                message: v["error"].as_str().map(str::to_string).unwrap_or_else(|| text.chars().take(200).collect()),
                retry_after: if status == 429 { retry_after.or(Some(Duration::from_secs(1))) } else { None },
            };
            attempt += 1;
            match err.retry_after {
                Some(wait) if attempt < 3 && wait <= Duration::from_secs(10) => tokio::time::sleep(wait).await,
                _ => return Err(err),
            }
        }
    }

    async fn api(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value, ApiError> {
        self.request(method, &self.cs(path), body, Duration::from_secs(30)).await
    }

    /// Use the saved or configured session; log in with the password when
    /// there is none (or `force`, after the token was rejected).
    async fn login(&self, force: bool) -> Result<(), ApiError> {
        if self.cfg.password.is_empty() {
            *self.auth.lock().unwrap() = (self.cfg.access_token.clone(), self.cfg.device_id.clone());
            return Ok(());
        }
        if !self.cfg.access_token.is_empty() || !self.cfg.device_id.is_empty() {
            eprintln!("matrix: password login is used; accessToken and deviceId are ignored");
        }
        let saved = Saved::load(&self.cfg);
        if !force && !saved.access_token.is_empty() {
            *self.auth.lock().unwrap() = (saved.access_token, saved.device_id);
            return Ok(());
        }
        let mut body = json!({
            "type": "m.login.password",
            "identifier": { "type": "m.id.user", "user": self.cfg.user_id },
            "password": self.cfg.password,
            "initial_device_display_name": "punibot",
        });
        // Log in again on the same device.
        if !saved.device_id.is_empty() {
            body["device_id"] = json!(saved.device_id);
        }
        *self.auth.lock().unwrap() = Default::default();
        let v = self.api(Method::POST, "/login", Some(&body)).await?;
        let token = v["access_token"].as_str().unwrap_or("").to_string();
        let device = v["device_id"].as_str().unwrap_or("").to_string();
        if token.is_empty() {
            return Err(ApiError { status: 500, errcode: String::new(), message: "login returned no access token".into(), retry_after: None });
        }
        Saved::update(&self.cfg, |s| {
            s.access_token = token.clone();
            s.device_id = device.clone();
        });
        *self.auth.lock().unwrap() = (token, device);
        Ok(())
    }

    /// Whether there is no use in signing in again. Once that has worked the address
    /// is right: a 404 then comes from a proxy whose server is away, and passes.
    fn refused(&self, e: &ApiError) -> bool {
        e.is_fatal() && (e.status != 404 || Saved::load(&self.cfg).device_id.is_empty())
    }

    fn detail(&self) -> String {
        let device = self.auth.lock().unwrap().1.clone();
        let mut d = format!("user {}", self.cfg.user_id);
        if !device.is_empty() {
            d.push_str(&format!(" (device {device})"));
        }
        if self.cfg.e2ee {
            d.push_str("; encryption not supported, encrypted rooms are skipped");
        }
        d
    }

    async fn fetch_display_name(&self) {
        let path = format!("/profile/{}/displayname", urlencoding::encode(&self.cfg.user_id));
        if let Ok(v) = self.api(Method::GET, &path, None).await {
            if let Some(n) = v["displayname"].as_str() {
                *self.display_name.lock().unwrap() = n.to_string();
            }
        }
    }

    async fn sync_once(&self, since: Option<&str>, full_state: bool, timeout_ms: u64) -> Result<Value, ApiError> {
        let limit = if since.is_none() { 1 } else { 50 };
        let filter = json!({
            "room": { "timeline": { "limit": limit }, "account_data": { "not_types": ["*"] }, "ephemeral": { "not_types": ["*"] } },
            "presence": { "not_types": ["*"] },
            "account_data": { "not_types": ["*"] },
        });
        let mut url = format!("{}?timeout={timeout_ms}&filter={}", self.cs("/sync"), urlencoding::encode(&filter.to_string()));
        if let Some(s) = since {
            url.push_str(&format!("&since={}", urlencoding::encode(s)));
        }
        if full_state {
            url.push_str("&full_state=true");
        }
        self.request(Method::GET, &url, None, Duration::from_millis(timeout_ms) + Duration::from_secs(30)).await
    }

    async fn join(&self, room_id: &str) {
        match self.api(Method::POST, &format!("/join/{}", urlencoding::encode(room_id)), Some(&json!({}))).await {
            Ok(_) => eprintln!("matrix: joined {room_id}"),
            Err(e) => eprintln!("matrix: cannot join {room_id}: {e}"),
        }
    }

    /// Run `fut` after the previous inbound task of the same room, as long as the
    /// channel runs: what is not done then is for the driver that comes after this one.
    fn enqueue<F>(&self, room: &str, stop: &Stop, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut chains = self.chains.lock().unwrap();
        chains.retain(|_, h| !h.is_finished());
        let prev = chains.remove(room);
        let mut stop = stop.clone();
        let h = tokio::spawn(async move {
            let work = async move {
                if let Some(p) = prev {
                    let _ = p.await;
                }
                fut.await
            };
            // (The one before has ended as well then: this one must not begin for it.)
            tokio::select! {
                biased;
                _ = stop.wait() => {}
                _ = work => {}
            }
        });
        chains.insert(room.to_string(), h);
    }

    /// A message goes on to PUNI in a task of its own, since its files take their
    /// time. Until then it is kept, or it would be lost when PUNI is closed meanwhile.
    fn take_in(self: &Arc<Self>, room_id: &str, ev: &Value, stop: &Stop) {
        let (me, room, ev) = (self.clone(), room_id.to_string(), ev.clone());
        match ev["type"].as_str().unwrap_or("") {
            "m.room.message" => {
                self.waiting.lock().unwrap().push((room.clone(), ev.clone()));
                self.enqueue(room_id, stop, async move {
                    let id = ev["event_id"].clone();
                    me.clone().on_message(room, ev).await;
                    let mut waiting = me.waiting.lock().unwrap();
                    waiting.retain(|(_, ev)| ev["event_id"] != id);
                    Saved::update(&me.cfg, |s| s.waiting = waiting.clone());
                });
            }
            "m.room.encrypted" => {
                let sender = ev["sender"].as_str().unwrap_or("").to_string();
                self.enqueue(room_id, stop, me.on_encrypted(room, sender));
            }
            _ => {}
        }
    }

    /// `earlier`: what the run before this one had taken in and not handed on.
    async fn handle_sync(self: &Arc<Self>, v: &Value, initial: bool, skip_before: Option<i64>, earlier: &[(String, Value)], stop: &Stop) {
        let rooms = &v["rooms"];
        for (room_id, inv) in rooms["invite"].as_object().into_iter().flatten() {
            let events = inv["invite_state"]["events"].as_array().cloned().unwrap_or_default();
            let me = events.iter().find(|e| e["type"] == "m.room.member" && e["state_key"].as_str() == Some(&self.cfg.user_id));
            let Some(sender) = me.and_then(|e| e["sender"].as_str()) else { continue };
            let direct = me.is_some_and(|e| e["content"]["is_direct"].as_bool() == Some(true));
            if self.ctx.is_allowed(sender) || direct {
                self.join(room_id).await;
            } else {
                eprintln!("matrix: ignoring invite to {room_id} from {sender} (not in allowFrom)");
            }
        }
        for room_id in rooms["leave"].as_object().into_iter().flat_map(|m| m.keys()) {
            self.rooms.lock().unwrap().remove(room_id);
        }
        for (room_id, r) in rooms["join"].as_object().into_iter().flatten() {
            {
                let mut map = self.rooms.lock().unwrap();
                let room = map.entry(room_id.clone()).or_default();
                for ev in r["state"]["events"].as_array().into_iter().flatten() {
                    room.apply_state(ev);
                }
                let summary = &r["summary"];
                if let Some(j) = summary["m.joined_member_count"].as_u64() {
                    room.joined = Some(j);
                    room.invited = Some(summary["m.invited_member_count"].as_u64().unwrap_or(0));
                }
            }
            for (_, ev) in earlier.iter().filter(|(room, _)| room == room_id) {
                self.take_in(room_id, ev, stop);
            }
            for ev in r["timeline"]["events"].as_array().into_iter().flatten() {
                if ev.get("state_key").is_some() {
                    if let Some(room) = self.rooms.lock().unwrap().get_mut(room_id) {
                        room.apply_state(ev);
                    }
                    continue;
                }
                let sender = ev["sender"].as_str().unwrap_or("");
                if initial || sender.is_empty() || sender == self.cfg.user_id {
                    continue;
                }
                if skip_before.is_some_and(|t| ev["origin_server_ts"].as_i64().unwrap_or(0) < t) {
                    continue;
                }
                self.take_in(room_id, ev, stop);
            }
        }
    }

    async fn on_encrypted(self: Arc<Self>, room_id: String, sender: String) {
        if !self.ctx.is_allowed(&sender) || !self.e2ee_noticed.lock().unwrap().insert(room_id.clone()) {
            return;
        }
        eprintln!("matrix: cannot read encrypted messages in {room_id} (end-to-end encryption is not supported)");
        let content = json!({
            "msgtype": "m.notice",
            "body": "I can't read encrypted messages: punibot does not support end-to-end encryption on Matrix. Please talk to me in a room without encryption.",
        });
        let _ = self.send_event(&room_id, &content, true).await;
    }

    async fn on_message(self: Arc<Self>, room_id: String, ev: Value) {
        let content = &ev["content"];
        if content["m.relates_to"]["rel_type"].as_str() == Some("m.replace") {
            return; // edits
        }
        let msgtype = content["msgtype"].as_str().unwrap_or("");
        let is_media = matches!(msgtype, "m.image" | "m.file" | "m.audio" | "m.video");
        if msgtype != "m.text" && !is_media {
            return; // notices (other bots), emotes, …
        }
        let sender = ev["sender"].as_str().unwrap_or("").to_string();
        let event_id = ev["event_id"].as_str().unwrap_or("").to_string();
        let body = content["body"].as_str().unwrap_or("").to_string();
        let (is_dm, room_name, sender_name, my_name) = {
            let rooms = self.rooms.lock().unwrap();
            let room = rooms.get(&room_id);
            (
                room.map(|r| r.member_count() <= 2).unwrap_or(false),
                room.map(|r| r.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| room_id.clone()),
                room.and_then(|r| r.display_name(&sender)),
                room.and_then(|r| r.display_name(&self.cfg.user_id)).unwrap_or_else(|| self.display_name.lock().unwrap().clone()),
            )
        };
        let policy = self.cfg.policy_for(&room_id).to_string();
        let mentioned = is_mentioned(content, &self.cfg.user_id, &my_name, self.cfg.allow_room_mentions);
        let listen = !is_dm && policy == "listen";
        if listen && !mentioned {
            if self.ctx.is_allowed(&sender) {
                self.buffer_listen(&room_id, &sender, if body.trim().is_empty() || is_media { "[attachment]" } else { &body });
            }
            return;
        }
        if !is_dm && !room_accepts(&policy, &room_id, &self.cfg.group_allow, mentioned) {
            return;
        }
        let allowed = self.ctx.is_allowed(&sender);
        let mut text = if is_media {
            // `body` is a caption only when `filename` is set and differs.
            match content["filename"].as_str() {
                Some(f) if f != body => body.clone(),
                _ => String::new(),
            }
        } else {
            strip_reply_fallback(&body)
        };
        if mentioned {
            text = strip_mention(&text, &self.cfg.user_id, &my_name);
        }
        let mut media = Vec::new();
        if allowed {
            if is_media {
                match self.fetch_media(content, msgtype).await {
                    Ok(p) => media.push(p),
                    Err(note) => text = format!("{text}\n{note}").trim().to_string(),
                }
            }
            // (`/stop` needs no quote, and does not wait for one.)
            if let Some(reply_id) = reply_target(content).filter(|_| !is_bare_command(&text)) {
                if let Some(q) = self.quote(&room_id, &reply_id).await {
                    text = with_quote(&q, &text);
                }
            }
            if listen {
                if let Some(c) = self.take_listen_context(&room_id, &text) {
                    text = format!("{c}\n\n{text}");
                }
            }
        }
        let root = thread_root(content);
        let mut meta = json!({ "room": room_name, "event_id": event_id });
        if let Some(r) = &root {
            meta["thread_root_event_id"] = json!(r);
            meta["thread_reply_to_event_id"] = json!(event_id);
        }
        let msg = Inbound {
            authorized: None,
            session_key: root.map(|r| format!("matrix:{room_id}:thread:{r}")),
            sender_id: sender,
            sender_name,
            chat_id: room_id,
            text,
            media,
            is_dm,
            authorization_id: None,
            meta,
        };
        let ch: Arc<dyn Channel> = self.clone();
        self.ctx.receive(ch, msg).await;
    }

    /// "[Reply to @x: …]" for the message being replied to.
    async fn quote(&self, room_id: &str, event_id: &str) -> Option<String> {
        let path = format!("/rooms/{}/event/{}", urlencoding::encode(room_id), urlencoding::encode(event_id));
        let ev = self.api(Method::GET, &path, None).await.ok()?;
        let body = strip_reply_fallback(ev["content"]["body"].as_str()?);
        let body: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let body = if body.chars().count() > 300 { body.chars().take(300).collect::<String>() + "…" } else { body };
        Some(format!("[Reply to {}: {body}]", ev["sender"].as_str().unwrap_or("someone")))
    }

    fn buffer_listen(&self, room_id: &str, sender: &str, body: &str) {
        let text: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(LISTEN_LINE_MAX_CHARS).collect();
        let mut map = self.listen.lock().unwrap();
        let (buf, dropped) = map.entry(room_id.to_string()).or_default();
        buf.push_back(format!("{sender}: {text}"));
        while buf.len() > LISTEN_MAX_MESSAGES || buf.iter().map(String::len).sum::<usize>() > LISTEN_MAX_CHARS {
            buf.pop_front();
            *dropped += 1;
        }
    }

    /// The buffered room transcript for a mention (not for commands; `/new` clears it).
    fn take_listen_context(&self, room_id: &str, text: &str) -> Option<String> {
        let mut map = self.listen.lock().unwrap();
        if text.trim_start().starts_with('/') {
            if text.trim().eq_ignore_ascii_case("/new") {
                map.remove(room_id);
            }
            return None;
        }
        let (buf, dropped) = map.remove(room_id)?;
        if buf.is_empty() {
            return None;
        }
        let notice = if dropped > 0 { format!("[{dropped} earlier messages not shown]\n") } else { String::new() };
        Some(format!(
            "Recent messages in this room not addressed to the bot (context; do not respond to these):\n{notice}{}",
            buf.into_iter().collect::<Vec<_>>().join("\n")
        ))
    }

    /// `maxMediaBytes`, lowered to the server's upload limit when it has one.
    async fn media_limit(&self) -> u64 {
        let server = *self
            .upload_limit
            .get_or_init(|| async {
                let hs = &self.cfg.homeserver;
                for url in [format!("{hs}/_matrix/client/v1/media/config"), format!("{hs}/_matrix/media/v3/config")] {
                    if let Ok(v) = self.request(Method::GET, &url, None, Duration::from_secs(15)).await {
                        return v["m.upload.size"].as_u64().filter(|n| *n > 0);
                    }
                }
                None
            })
            .await;
        match server {
            Some(s) if self.cfg.max_media_bytes > 0 => self.cfg.max_media_bytes.min(s),
            _ => self.cfg.max_media_bytes,
        }
    }

    /// Download an inbound attachment; `Err` is a note for the model.
    async fn fetch_media(&self, content: &Value, msgtype: &str) -> Result<PathBuf, String> {
        let default = if msgtype == "m.file" { "attachment" } else { msgtype.trim_start_matches("m.") };
        let mut name = content["filename"].as_str().or(content["body"].as_str()).map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n).trim().to_string()).unwrap_or_default();
        if name.is_empty() {
            name = default.to_string();
        }
        if content["file"].is_object() {
            return Err(format!("[attachment: {name} - encrypted, not supported]"));
        }
        let mime = content["info"]["mimetype"].as_str().unwrap_or("");
        if Path::new(&name).extension().is_none() {
            if let Some(ext) = ext_for_mime(mime) {
                name = format!("{name}.{ext}");
            }
        }
        let too_large = format!("[attachment: {name} - too large]");
        let failed = format!("[attachment: {name} - download failed]");
        let limit = self.media_limit().await;
        if limit == 0 || content["info"]["size"].as_u64().is_some_and(|s| s > limit) {
            return Err(too_large);
        }
        let Some((server, media_id)) = content["url"].as_str().and_then(|u| u.strip_prefix("mxc://")).and_then(|r| r.split_once('/')) else {
            return Err(failed);
        };
        if server.is_empty() || media_id.is_empty() {
            return Err(failed);
        }
        let _slot = self.media_slots.acquire().await.map_err(|_| failed.clone())?;
        let auth = format!("Bearer {}", self.token());
        let (s, m, hs) = (urlencoding::encode(server), urlencoding::encode(media_id), &self.cfg.homeserver);
        let dir = self.ctx.media_dir();
        let mut last = String::new();
        for url in [format!("{hs}/_matrix/client/v1/media/download/{s}/{m}?allow_remote=true"), format!("{hs}/_matrix/media/v3/download/{s}/{m}?allow_remote=true")] {
            match util::download(&self.ctx.http, &url, Some(&auth), &dir, &name, limit).await {
                Ok(p) => return Ok(p),
                Err(e) if e.contains("larger than") => return Err(too_large),
                Err(e) => last = e,
            }
        }
        eprintln!("matrix: download of {name} failed: {last}");
        Err(failed)
    }

    /// Posts one event. What must arrive (`surely`) is tried again after an error
    /// that passes, under the same number: by that the server knows an event it
    /// has taken already, when only its answer was lost.
    async fn send_event(&self, room_id: &str, content: &Value, surely: bool) -> Result<String, ApiError> {
        let txn = uuid::Uuid::new_v4().simple().to_string();
        let path = format!("/rooms/{}/send/m.room.message/{txn}", urlencoding::encode(room_id));
        let mut pauses = [1, 3].into_iter().filter(|_| surely);
        loop {
            let e = match self.api(Method::PUT, &path, Some(content)).await {
                Ok(v) => return Ok(v["event_id"].as_str().unwrap_or("").to_string()),
                Err(e) => e,
            };
            let Some(pause) = pauses.next().filter(|_| !e.is_fatal()) else { return Err(e) };
            tokio::time::sleep(e.retry_after.unwrap_or(Duration::from_secs(pause)).min(Duration::from_secs(60))).await;
        }
    }

    async fn redact(&self, room_id: &str, event_id: &str) {
        let txn = uuid::Uuid::new_v4().simple().to_string();
        let path = format!("/rooms/{}/redact/{}/{txn}", urlencoding::encode(room_id), urlencoding::encode(event_id));
        if let Err(e) = self.api(Method::PUT, &path, Some(&json!({}))).await {
            eprintln!("matrix: redact failed: {e}");
        }
    }

    /// Upload a file and post it.
    async fn send_file(&self, room_id: &str, path: &Path, limit: u64, relates: Option<&Value>) -> Result<(), SendError> {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "attachment".into());
        let unread = |e: std::io::Error| SendError::fatal(format!("cannot be read: {e}"));
        let size = std::fs::metadata(path).map(|m| m.len()).map_err(unread)?;
        if limit == 0 {
            return Err(SendError::fatal("the setting maxMediaBytes of this channel is 0: no files"));
        } else if size > limit {
            return Err(SendError::fatal(too_large(limit, "this Matrix server, or the setting maxMediaBytes,")));
        }
        let data = tokio::fs::read(path).await.map_err(unread)?;
        let mime = util::mime_for(path);
        let url = format!("{}/_matrix/media/v3/upload?filename={}", self.cfg.homeserver, urlencoding::encode(&name));
        let resp = self
            .ctx
            .http
            .post(url)
            .bearer_auth(self.token())
            .header(reqwest::header::CONTENT_TYPE, mime)
            .body(data)
            .timeout(util::time_for(size).max(Duration::from_secs(300)))
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        let Some(uri) = v["content_uri"].as_str().filter(|u| status.is_success() && u.starts_with("mxc://")) else {
            return Err(SendError::from_status(status.as_u16(), format!("upload: HTTP {} {}", status.as_u16(), v["error"].as_str().unwrap_or(""))));
        };
        let mut content = json!({
            "msgtype": msgtype_for_mime(mime),
            "body": name,
            "filename": name,
            "info": { "mimetype": mime, "size": size },
            "url": uri,
            "m.mentions": {},
        });
        if let Some(r) = relates {
            content["m.relates_to"] = r.clone();
        }
        // (That has been tried several times by now: not uploaded once more for it.)
        self.send_event(room_id, &content, true).await.map(|_| ()).map_err(|e| SendError::fatal(e.to_string()))
    }

    async fn set_typing(&self, room_id: &str, on: bool) {
        let path = format!("/rooms/{}/typing/{}", urlencoding::encode(room_id), urlencoding::encode(&self.cfg.user_id));
        let body = if on { json!({ "typing": true, "timeout": TYPING_TIMEOUT_MS }) } else { json!({ "typing": false }) };
        let _ = self.api(Method::PUT, &path, Some(&body)).await;
    }
}

fn stream_key(target: &Target, stream_id: &str) -> String {
    format!("{}\0{stream_id}", target.chat_id)
}

#[async_trait]
impl Channel for Matrix {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        self.alive.store(true, Ordering::SeqCst);
        let _guard = AliveGuard(self.alive.clone());
        if self.cfg.e2ee {
            eprintln!("matrix: e2eeEnabled is set, but punibot does not support end-to-end encryption; encrypted rooms are skipped");
        }
        let mut attempt = 0u32;
        loop {
            match self.login(false).await {
                Ok(()) => break,
                Err(e) if self.refused(&e) => return Err(format!("Matrix login failed: {e}")),
                Err(e) => {
                    self.ctx.set_reconnecting(&e.to_string());
                    if !stop.sleep(e.retry_after.unwrap_or(util::backoff(attempt))).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        }
        self.fetch_display_name().await;
        let saved = Saved::load(&self.cfg);
        let mut since = Some(saved.next_batch).filter(|s| !s.is_empty());
        // After a restart, skip what arrived while we were away (nanobot #3553), but
        // not what was here already and had not gone on to PUNI.
        let mut skip_before = since.as_ref().map(|_| now_ms());
        let mut earlier = saved.waiting;
        earlier.retain(|(_, ev)| now_ms() - ev["origin_server_ts"].as_i64().unwrap_or(0) < WAITS_MS);
        let mut full_state = true;
        let mut relogged = false;
        attempt = 0;
        loop {
            let timeout = if full_state { 0 } else { SYNC_TIMEOUT_MS };
            let res = tokio::select! {
                r = self.sync_once(since.as_deref(), full_state, timeout) => r,
                _ = stop.wait() => return Ok(()),
            };
            match res {
                Ok(v) => {
                    if full_state || attempt > 0 {
                        self.ctx.set_connected(Some(self.detail()));
                    }
                    attempt = 0;
                    relogged = false;
                    self.handle_sync(&v, since.is_none(), skip_before, &std::mem::take(&mut earlier), &stop).await;
                    if let Some(nb) = v["next_batch"].as_str().filter(|s| !s.is_empty()) {
                        if since.as_deref() != Some(nb) {
                            let waiting = self.waiting.lock().unwrap();
                            Saved::update(&self.cfg, |s| {
                                s.next_batch = nb.to_string();
                                s.waiting = waiting.clone();
                            });
                        }
                        since = Some(nb.to_string());
                    }
                    full_state = false;
                    skip_before = None;
                }
                Err(e) if e.is_auth() && !self.cfg.password.is_empty() && !relogged => match self.login(true).await {
                    // (A token that is refused although it is new ends the channel.)
                    Ok(()) => relogged = true,
                    Err(e) if self.refused(&e) => return Err(format!("Matrix login failed: {e}")),
                    // That passes. Until then there is no token: the next sync is
                    // refused as well, and leads here again.
                    Err(e) => {
                        eprintln!("matrix: signing in again failed: {e}");
                        self.ctx.set_reconnecting(&e.to_string());
                        if !stop.sleep(e.retry_after.unwrap_or(util::backoff(attempt))).await {
                            return Ok(());
                        }
                        attempt += 1;
                    }
                },
                Err(e) if e.is_auth() || e.errcode == "M_FORBIDDEN" => return Err(format!("Matrix rejected the access token: {e}")),
                Err(e) => {
                    if stop.is_set() {
                        return Ok(());
                    }
                    eprintln!("matrix: sync failed: {e}");
                    self.ctx.set_reconnecting(&e.to_string());
                    if !stop.sleep(e.retry_after.unwrap_or(util::backoff(attempt + 1))).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let room = &msg.target.chat_id;
        let relates = relates_to(&msg.target.meta, self.cfg.reply_to_message);
        let mut parts = util::Parts::new();
        if !msg.media.is_empty() {
            let limit = self.media_limit().await;
            for p in &msg.media {
                while parts.file(p, self.send_file(room, p, limit, relates.as_ref()).await).await {}
            }
        }
        let text = buttons_as_text(&msg.text, &msg.buttons);
        if text.trim().is_empty() {
            return parts.end();
        }
        for (i, chunk) in split_message(&text, CHUNK_CHARS, false).iter().enumerate() {
            let rel = if i == 0 || is_thread(relates.as_ref()) { relates.as_ref() } else { None };
            self.send_event(room, &text_content(chunk, None, rel), true).await.map_err(|e| parts.cut_off(e.to_send()))?;
            parts.said(chunk);
        }
        parts.end()
    }

    fn streaming(&self) -> bool {
        self.cfg.streaming
    }

    fn stream_interval(&self) -> Duration {
        Duration::from_secs(2)
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let key = stream_key(target, stream_id);
        let relates = relates_to(&target.meta, self.cfg.reply_to_message);
        let chunks = split_message(text, CHUNK_CHARS, false);
        let mut parts = util::Parts::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let shown = self.streams.lock().unwrap().get(&key).and_then(|s| s.get(i).cloned());
            match shown {
                Some((_, old)) if &old == chunk => {}
                Some((id, _)) => {
                    self.send_event(&target.chat_id, &text_content(chunk, Some(&id), None), done).await.map_err(|e| parts.cut_off(e.to_send()))?;
                    if let Some(s) = self.streams.lock().unwrap().get_mut(&key).and_then(|s| s.get_mut(i)) {
                        s.1 = chunk.clone();
                    }
                }
                None => {
                    let rel = if i == 0 || is_thread(relates.as_ref()) { relates.as_ref() } else { None };
                    let id = self.send_event(&target.chat_id, &text_content(chunk, None, rel), done).await.map_err(|e| parts.cut_off(e.to_send()))?;
                    self.streams.lock().unwrap().entry(key.clone()).or_default().push((id, chunk.clone()));
                }
            }
            parts.said(chunk);
        }
        if done {
            let extra: Vec<(String, String)> = self.streams.lock().unwrap().remove(&key).unwrap_or_default().into_iter().skip(chunks.len()).collect();
            for (id, _) in extra {
                self.redact(&target.chat_id, &id).await;
            }
        }
        Ok(())
    }

    async fn stream_discard(&self, target: &Target, stream_id: &str) {
        let shown = self.streams.lock().unwrap().remove(&stream_key(target, stream_id)).unwrap_or_default();
        for (id, _) in shown {
            self.redact(&target.chat_id, &id).await;
        }
    }

    async fn turn_started(&self, target: &Target) {
        let room = target.chat_id.clone();
        self.set_typing(&room, true).await;
        let (http, alive) = (self.ctx.http.clone(), self.alive.clone());
        let url = self.cs(&format!("/rooms/{}/typing/{}", urlencoding::encode(&room), urlencoding::encode(&self.cfg.user_id)));
        let token = self.token();
        // Typing expires after 30 s: refresh it while the turn runs (at most an hour).
        let h = tokio::spawn(async move {
            for _ in 0..180 {
                tokio::time::sleep(TYPING_KEEPALIVE).await;
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                let body = json!({ "typing": true, "timeout": TYPING_TIMEOUT_MS });
                let _ = http.put(&url).bearer_auth(&token).json(&body).timeout(Duration::from_secs(15)).send().await;
            }
        });
        if let Some(old) = self.typing.lock().unwrap().insert(room, h) {
            old.abort();
        }
    }

    async fn turn_finished(&self, target: &Target) {
        if let Some(h) = self.typing.lock().unwrap().remove(&target.chat_id) {
            h.abort();
        }
        self.set_typing(&target.chat_id, false).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_policies() {
        let allow = vec!["!a:x".to_string()];
        assert!(room_accepts("open", "!b:x", &allow, false));
        assert!(room_accepts("allowlist", "!a:x", &allow, false));
        assert!(!room_accepts("allowlist", "!b:x", &allow, true));
        assert!(!room_accepts("mention", "!a:x", &allow, false));
        assert!(room_accepts("mention", "!a:x", &allow, true));
        assert!(room_accepts("listen", "!a:x", &allow, true));
        assert!(!room_accepts("bogus", "!a:x", &allow, true));
    }

    #[test]
    fn mentions() {
        let me = "@bot:matrix.org";
        assert!(!is_mentioned(&json!({ "body": "Hello" }), me, "Bot", false));
        assert!(is_mentioned(&json!({ "body": "Hello", "m.mentions": { "user_ids": [me] } }), me, "", false));
        // m.mentions present: no body matching.
        assert!(!is_mentioned(&json!({ "body": "Bot: hi", "m.mentions": {} }), me, "Bot", false));
        let room = json!({ "body": "@room hi", "m.mentions": { "room": true } });
        assert!(!is_mentioned(&room, me, "", false));
        assert!(is_mentioned(&room, me, "", true));
        // Legacy clients.
        assert!(is_mentioned(&json!({ "body": "Bot: hi" }), me, "Bot", false));
        assert!(!is_mentioned(&json!({ "body": "Bottle" }), me, "Bot", false));
        assert!(is_mentioned(&json!({ "body": "x", "formatted_body": "<a href=\"https://matrix.to/#/@bot:matrix.org\">B</a>" }), me, "", false));
    }

    #[test]
    fn mention_stripping() {
        assert_eq!(strip_mention("Bot: what time is it?", "@bot:x", "Bot"), "what time is it?");
        assert_eq!(strip_mention("@bot:x hi", "@bot:x", "Bot"), "hi");
        assert_eq!(strip_mention("Bottle of water", "@bot:x", "Bot"), "Bottle of water");
    }

    #[test]
    fn reply_fallback_and_relations() {
        assert_eq!(strip_reply_fallback("> <@a:x> old\n> more\n\nnew text"), "new text");
        assert_eq!(strip_reply_fallback("plain"), "plain");
        let thread = json!({ "m.relates_to": { "rel_type": "m.thread", "event_id": "$root", "is_falling_back": true, "m.in_reply_to": { "event_id": "$prev" } } });
        assert_eq!(thread_root(&thread).as_deref(), Some("$root"));
        assert_eq!(reply_target(&thread), None);
        let reply = json!({ "m.relates_to": { "m.in_reply_to": { "event_id": "$q" } } });
        assert_eq!(reply_target(&reply).as_deref(), Some("$q"));

        let meta = json!({ "event_id": "$e" });
        assert_eq!(relates_to(&meta, true), Some(json!({ "m.in_reply_to": { "event_id": "$e" } })));
        assert_eq!(relates_to(&meta, false), None);
        let meta = json!({ "event_id": "$e", "thread_root_event_id": "$r", "thread_reply_to_event_id": "$e" });
        let r = relates_to(&meta, false).unwrap();
        assert_eq!(r["rel_type"], "m.thread");
        assert_eq!(r["event_id"], "$r");
        assert_eq!(r["m.in_reply_to"]["event_id"], "$e");
    }

    #[test]
    fn what_passes_is_no_refusal() {
        let fatal = |status| ApiError { status, errcode: String::new(), message: String::new(), retry_after: None }.is_fatal();
        assert_eq!([0, 400, 403, 404, 408, 429, 500, 502].map(fatal), [false, true, true, true, false, false, false, false]);
    }

    #[test]
    fn text_content_with_markdown_and_edits() {
        let c = text_content("*Hello* **World**", None, None);
        assert_eq!(c["msgtype"], "m.text");
        assert_eq!(c["body"], "*Hello* **World**");
        assert_eq!(c["format"], HTML_FORMAT);
        assert_eq!(c["formatted_body"], "<p><em>Hello</em> <strong>World</strong></p>");
        assert_eq!(c["m.mentions"], json!({}));
        let plain = text_content("just text", None, Some(&json!({ "m.in_reply_to": { "event_id": "$x" } })));
        assert!(plain.get("formatted_body").is_none());
        assert_eq!(plain["m.relates_to"]["m.in_reply_to"]["event_id"], "$x");
        let edit = text_content("Updated message", Some("$orig"), None);
        assert_eq!(edit["m.new_content"]["body"], "Updated message");
        assert_eq!(edit["m.relates_to"], json!({ "rel_type": "m.replace", "event_id": "$orig" }));
        assert_eq!(edit["body"], "* Updated message");
    }

    #[test]
    fn room_members_and_dm_detection() {
        let mut r = Room::default();
        for (u, m) in [("@bot:x", "join"), ("@a:x", "join")] {
            r.apply_state(&json!({ "type": "m.room.member", "state_key": u, "content": { "membership": m, "displayname": "A" } }));
        }
        assert_eq!(r.member_count(), 2);
        r.apply_state(&json!({ "type": "m.room.member", "state_key": "@c:x", "content": { "membership": "invite" } }));
        assert_eq!(r.member_count(), 3);
        r.apply_state(&json!({ "type": "m.room.member", "state_key": "@c:x", "content": { "membership": "leave" } }));
        assert_eq!(r.member_count(), 2);
        assert_eq!(r.display_name("@a:x").as_deref(), Some("A"));
    }

    #[test]
    fn mime_helpers() {
        assert_eq!(ext_for_mime("image/jpeg"), Some("jpg"));
        assert_eq!(ext_for_mime("audio/ogg; codecs=opus"), Some("ogg"));
        assert_eq!(msgtype_for_mime("image/png"), "m.image");
        assert_eq!(msgtype_for_mime("application/pdf"), "m.file");
    }
}
