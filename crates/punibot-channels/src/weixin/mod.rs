//! Personal WeChat (微信) through the iLink bot API, ported from nanobot's
//! `channels/weixin` (protocol of `@tencent-weixin/openclaw-weixin` 2.4.6):
//! HTTP long polling (`getupdates`), replies tied to the per-user
//! `context_token` (with nanobot's local send budget per token and
//! deferred replies), media through the CDN encrypted with AES-128-ECB,
//! the typing indicator, and the QR sign-in ([`login`]).
//!
//! Config (`channels.weixin`): `token` (written by the QR sign-in),
//! `allowFrom`, `baseUrl`, `cdnBaseUrl`, `routeTag`, `stateDir`,
//! `pollTimeout`, `sendProgress`, `sendToolHints` (both off by default, as
//! in nanobot: every message uses up the context's quota),
//! `replyProgressMessages` (turns both on), `contextMessageBudget`,
//! `blockStreaming`, `blockStreamingMinChars`, `blockStreamingMaxMessages`,
//! `useProxy`. The sync cursor, context tokens and typing tickets are kept
//! in `<stateDir or data>/weixin/account.json` (nanobot's format).

pub mod crypto;
mod login;

use crate::util;
use base64::Engine;
use futures_util::StreamExt;
use punibot_core::channels::text::{is_bare_command, open_fence, split_message, with_quote};
use punibot_core::channels::{
    async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, Login, OutKind, Outbound, SendError, Stop, Target,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::task::AbortHandle;

pub const DEFAULT_BASE: &str = "https://ilinkai.weixin.qq.com";
pub const DEFAULT_CDN: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
const CHANNEL_VERSION: &str = "2.4.6";
/// `iLink-App-ClientVersion`: major << 16 | minor << 8 | patch of 2.4.6.
const CLIENT_VERSION: u32 = (2 << 16) | (4 << 8) | 6;
const MAX_MESSAGE_LEN: usize = 1800;

const ITEM_TEXT: i64 = 1;
const ITEM_IMAGE: i64 = 2;
const ITEM_VOICE: i64 = 3;
const ITEM_FILE: i64 = 4;
const ITEM_VIDEO: i64 = 5;
const MESSAGE_TYPE_BOT: i64 = 2;
const MESSAGE_STATE_FINISH: i64 = 2;

const ERR_CONTEXT_RESTRICTED: i64 = -2;
const ERR_INVALID_ARGUMENT: i64 = -3;
const ERR_STALE_TOKEN: i64 = -14;

const AUTH_EXPIRED: &str = "WeChat login expired. Sign in again (Settings → Channels → WeChat → Sign in) and scan the new QR code.";
const NOT_SIGNED_IN: &str = "WeChat is not signed in: use Sign in in Settings and scan the QR code with WeChat.";

/// A cached context token older than this is refreshed with `getconfig`
/// before sending (iLink expires them after ~90-160 s of inactivity).
const CONTEXT_TOKEN_MAX_AGE: Duration = Duration::from_secs(60);
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
const BACKOFF_DELAY: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const TYPING_TICKET_TTL_S: f64 = 24.0 * 3600.0;
const TYPING_KEEPALIVE: Duration = Duration::from_secs(5);
const CONFIG_RETRY_INITIAL_S: f64 = 2.0;
const CONFIG_RETRY_MAX_S: f64 = 3600.0;
const API_TIMEOUT: Duration = Duration::from_secs(15);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DEFERRED_PER_CHAT: usize = 3;
const MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "bmp", "webp", "tiff", "ico", "svg"];
const VIDEO_EXTS: &[&str] = &["mp4", "avi", "mov", "mkv", "webm", "flv"];
const VOICE_EXTS: &[&str] = &["mp3", "wav", "amr", "silk", "ogg", "m4a", "aac", "flac"];

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "weixin"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        Ok(Arc::new(Weixin::new(ctx)))
    }

    /// nanobot's validation only checks that a login exists (the token is
    /// checked for real when polling starts).
    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let s = Settings::from_ctx(ctx);
        if !ctx.str("token").is_empty() {
            return Ok("WeChat: signed in".into());
        }
        if !load_account(&s.state_dir).token.trim().is_empty() {
            return Ok("WeChat: saved login found".into());
        }
        Err(NOT_SIGNED_IN.into())
    }

    fn supports_login(&self) -> bool {
        true
    }

    async fn login(&self, ctx: &ChannelContext, login: Login) -> Result<Map<String, Value>, String> {
        login::qr_login(ctx, &login).await
    }
}

// ---------------------------------------------------------------------------
// Settings and saved state

struct Settings {
    base_url: String,
    base_url_set: bool,
    cdn_base: String,
    route_tag: String,
    state_dir: PathBuf,
    poll_timeout: u64,
    send_progress: bool,
    send_tool_hints: bool,
    budget: u32,
    block_streaming: bool,
    block_min: usize,
    block_max: u32,
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Self {
        let progress_all = ctx.bool("replyProgressMessages", false);
        let dir = ctx.str("stateDir");
        Self {
            base_url: ctx.str_or("baseUrl", DEFAULT_BASE).trim_end_matches('/').to_string(),
            base_url_set: !ctx.str("baseUrl").is_empty(),
            cdn_base: ctx.str_or("cdnBaseUrl", DEFAULT_CDN).trim_end_matches('/').to_string(),
            route_tag: ctx.str("routeTag"),
            state_dir: if dir.is_empty() { punibot_core::config::data_dir().join("weixin") } else { PathBuf::from(dir) },
            poll_timeout: ctx.int("pollTimeout", 35).clamp(5, 300) as u64,
            send_progress: progress_all || ctx.bool("sendProgress", false),
            send_tool_hints: progress_all || ctx.bool("sendToolHints", false),
            budget: ctx.int("contextMessageBudget", 8).clamp(1, 10) as u32,
            block_streaming: ctx.bool("blockStreaming", false),
            block_min: ctx.int("blockStreamingMinChars", 1200).clamp(200, 1800) as usize,
            block_max: ctx.int("blockStreamingMaxMessages", 3).clamp(1, 4) as u32,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct TypingTicket {
    ticket: String,
    ever_succeeded: bool,
    next_fetch_at: f64,
    retry_delay_s: f64,
}

/// `account.json`, compatible with nanobot's.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Account {
    token: String,
    get_updates_buf: String,
    context_tokens: HashMap<String, String>,
    typing_tickets: HashMap<String, TypingTicket>,
    base_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    replaced_config_token_sha256: String,
    /// Messages behind `get_updates_buf` that were handed on all the same (PUNI's
    /// own key): when WeChat delivers them again they are not answered twice.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    handled: Vec<String>,
}

fn account_path(dir: &Path) -> PathBuf {
    dir.join("account.json")
}

fn load_account(dir: &Path) -> Account {
    let Ok(text) = std::fs::read_to_string(account_path(dir)) else { return Account::default() };
    serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default()
}

/// The file is replaced in one go: a channel that starts anew may read it while
/// the old one still writes, and half of it would be a lost sign-in.
fn write_account(dir: &Path, acc: &Account) {
    let _ = std::fs::create_dir_all(dir);
    if let Ok(text) = serde_json::to_string(acc) {
        let (path, tmp) = (account_path(dir), dir.join("account.json.tmp"));
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)) {
            eprintln!("weixin: cannot save account state: {e}");
        }
    }
}

fn now_s() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn rand_unit() -> f64 {
    u32::from_le_bytes(crypto::random_bytes::<4>()) as f64 / u32::MAX as f64
}

// ---------------------------------------------------------------------------
// HTTP API

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The context token cannot send more right now (`-2`).
    Quota,
    /// The bot token is stale (`-14`).
    Auth,
    Other,
}

#[derive(Debug, Clone)]
enum ApiError {
    Network { msg: String, timeout: bool },
    Http(u16),
    Api { kind: Kind, code: i64, msg: String, retryable: bool },
}

impl ApiError {
    fn kind(&self) -> Kind {
        match self {
            ApiError::Api { kind, .. } => *kind,
            _ => Kind::Other,
        }
    }
    fn retryable(&self) -> bool {
        match self {
            ApiError::Network { .. } => true,
            ApiError::Http(s) => retryable_status(*s),
            ApiError::Api { retryable, .. } => *retryable,
        }
    }
    fn quota(msg: impl Into<String>) -> Self {
        ApiError::Api { kind: Kind::Quota, code: ERR_CONTEXT_RESTRICTED, msg: msg.into(), retryable: false }
    }
    fn other(msg: impl Into<String>) -> Self {
        ApiError::Api { kind: Kind::Other, code: 0, msg: msg.into(), retryable: false }
    }
    fn to_send_error(&self) -> SendError {
        SendError { message: self.to_string(), retryable: self.retryable(), retry_after: None }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Network { msg, .. } => write!(f, "network error: {msg}"),
            ApiError::Http(s) => write!(f, "HTTP {s}"),
            // (Not WeChat's words but PUNI's: see `other`.)
            ApiError::Api { code: 0, msg, .. } => f.write_str(msg),
            ApiError::Api { code, msg, .. } => write!(f, "WeChat error {code}: {msg}"),
        }
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::Network { timeout: e.is_timeout(), msg: e.without_url().to_string() }
    }
}

fn retryable_status(s: u16) -> bool {
    matches!(s, 408 | 425 | 429) || s >= 500
}

/// An int field that may be sent as a number or a string.
fn int_field(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `ret`/`errcode` → error, with the codes nanobot treats specially.
fn check(data: &Value) -> Result<(), ApiError> {
    let (ret, errcode) = (int_field(data, "ret"), int_field(data, "errcode"));
    if ret == 0 && errcode == 0 {
        return Ok(());
    }
    let code = if errcode != 0 { errcode } else { ret };
    let msg = str_field(data, "errmsg").to_string();
    let kind = if ret == ERR_CONTEXT_RESTRICTED || errcode == ERR_CONTEXT_RESTRICTED {
        Kind::Quota
    } else if ret == ERR_STALE_TOKEN || errcode == ERR_STALE_TOKEN {
        Kind::Auth
    } else {
        Kind::Other
    };
    let msg = match (kind, msg.is_empty()) {
        (Kind::Quota, true) => "context token expired, quota exhausted, or sending restricted".into(),
        (Kind::Auth, true) => "bot token is stale; scan a new QR code".into(),
        (_, true) => "no error message".into(),
        _ => msg,
    };
    Err(ApiError::Api { kind, code, msg, retryable: false })
}

fn base_info() -> Value {
    json!({ "channel_version": CHANNEL_VERSION, "bot_agent": concat!("punibot/", env!("CARGO_PKG_VERSION"), " (rust)") })
}

/// nanobot's `_make_headers`: a fresh random `X-WECHAT-UIN` per request.
fn headers(token: &str, route_tag: &str) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderValue};
    let mut h = HeaderMap::new();
    let uin = u32::from_be_bytes(crypto::random_bytes::<4>()).to_string();
    let mut put = |k: &'static str, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(k, v);
        }
    };
    put("X-WECHAT-UIN", &base64::engine::general_purpose::STANDARD.encode(uin));
    put("Content-Type", "application/json");
    put("AuthorizationType", "ilink_bot_token");
    put("iLink-App-Id", "bot");
    put("iLink-App-ClientVersion", &CLIENT_VERSION.to_string());
    if !token.is_empty() {
        put("Authorization", &format!("Bearer {token}"));
    }
    if !route_tag.is_empty() {
        put("SKRouteTag", route_tag);
    }
    h
}

async fn read_json(resp: reqwest::Response) -> Result<Value, ApiError> {
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Err(ApiError::Http(status));
    }
    let bad = |m: &str| ApiError::Api { kind: Kind::Other, code: 0, msg: m.into(), retryable: true };
    let v: Value = resp.json().await.map_err(|_| bad("server returned invalid JSON"))?;
    if !v.is_object() {
        return Err(bad("server returned a non-object JSON payload"));
    }
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
/// POST `<base>/<endpoint>`; `base_info` is added to the body unless the
/// body is not an object or `with_info` is false.
async fn post(
    http: &reqwest::Client,
    base: &str,
    endpoint: &str,
    mut body: Value,
    token: &str,
    route_tag: &str,
    timeout: Duration,
    with_info: bool,
) -> Result<Value, ApiError> {
    if let (true, Some(o)) = (with_info, body.as_object_mut()) {
        o.entry("base_info").or_insert_with(base_info);
    }
    let url = format!("{}/{endpoint}", base.trim_end_matches('/'));
    let resp = http.post(url).headers(headers(token, route_tag)).json(&body).timeout(timeout).send().await?;
    read_json(resp).await
}

async fn get(http: &reqwest::Client, url: &str, route_tag: &str, timeout: Duration) -> Result<Value, ApiError> {
    let resp = http.get(url).headers(headers("", route_tag)).timeout(timeout).send().await?;
    read_json(resp).await
}

/// GET a CDN URL into memory (bounded).
async fn fetch_bytes(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, ApiError> {
    let resp = http.get(url).timeout(Duration::from_secs(120)).send().await?;
    if !resp.status().is_success() {
        return Err(ApiError::Http(resp.status().as_u16()));
    }
    if resp.content_length().is_some_and(|n| n > MAX_MEDIA_BYTES) {
        return Err(ApiError::other("file too large"));
    }
    let mut data = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        data.extend_from_slice(&chunk?);
        if data.len() as u64 > MAX_MEDIA_BYTES {
            return Err(ApiError::other("file too large"));
        }
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// Text

fn code_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"```[\s\S]*?```|`[^`\n]*`").expect("valid regex"))
}

/// nanobot's `sanitize_weixin_markdown`: outside code, drop images and
/// `~~`, turn `<`/`>` into full-width forms (WeChat hides text after a bare
/// `<`), drop `#####`/`######` heading marks.
pub fn sanitize(content: &str) -> String {
    static IMG: OnceLock<regex::Regex> = OnceLock::new();
    static HEAD: OnceLock<regex::Regex> = OnceLock::new();
    let img = IMG.get_or_init(|| regex::Regex::new(r"!\[[^\]]*\]\([^)]*\)").expect("valid regex"));
    let head = HEAD.get_or_init(|| regex::Regex::new(r"(?m)^#{5,6}\s+").expect("valid regex"));
    let clean = |t: &str| {
        let t = img.replace_all(t, "");
        let t = t.replace('<', "＜").replace('>', "＞").replace("~~", "");
        head.replace_all(&t, "").into_owned()
    };
    let mut out = String::new();
    let mut last = 0;
    for m in code_re().find_iter(content) {
        out.push_str(&clean(&content[last..m.start()]));
        out.push_str(m.as_str());
        last = m.end();
    }
    out.push_str(&clean(&content[last..]));
    out
}

fn rfind_chars(hay: &[char], needle: &[char]) -> Option<usize> {
    (0..=hay.len().checked_sub(needle.len())?).rev().find(|&i| hay[i..i + needle.len()] == *needle)
}

/// Where to cut `cand` (characters): last blank line, last line break, after
/// the last sentence mark or space, else the end (nanobot's rules).
fn cut_point(cand: &[char]) -> usize {
    for needle in [&['\n', '\n'][..], &['\n'][..]] {
        if let Some(i) = rfind_chars(cand, needle).filter(|&i| i > 0) {
            return i;
        }
    }
    "。！？；.!?; ".chars().filter_map(|m| cand.iter().rposition(|&c| c == m)).max().map(|p| p + 1).unwrap_or(cand.len())
}

/// nanobot's `split_weixin_message`: sanitize, then cut into pieces of at
/// most `max_len` characters (0: not at all), as for every other channel.
pub fn split_weixin_message(content: &str, max_len: usize) -> Vec<String> {
    let clean = sanitize(content);
    let content = clean.trim();
    if content.is_empty() {
        return Vec::new();
    }
    // (What just fits stays one: `split_message` keeps room to close a block.)
    if max_len == 0 || content.chars().count() <= max_len {
        return vec![content.to_string()];
    }
    split_message(content, max_len, false)
}

/// `[引用: title | text]` prefix of a quoted message (nanobot).
fn quote_prefix(ref_msg: &Value) -> Option<String> {
    let item = ref_msg.get("message_item");
    let mut parts: Vec<&str> = Vec::new();
    if let Some(t) = ref_msg.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        parts.push(t);
    }
    if let Some(t) = item.and_then(|i| i.pointer("/text_item/text")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
        parts.push(t);
    }
    (!parts.is_empty()).then(|| format!("[引用: {}]", parts.join(" | ")))
}

fn is_media_type(t: i64) -> bool {
    matches!(t, ITEM_IMAGE | ITEM_VOICE | ITEM_FILE | ITEM_VIDEO)
}

fn media_kind(t: i64) -> (&'static str, &'static str) {
    match t {
        ITEM_IMAGE => ("image", "image_item"),
        ITEM_VOICE => ("voice", "voice_item"),
        ITEM_FILE => ("file", "file_item"),
        _ => ("video", "video_item"),
    }
}

fn has_locator(media: Option<&Value>) -> bool {
    media.is_some_and(|m| !str_field(m, "encrypt_query_param").is_empty() || !str_field(m, "full_url").trim().is_empty())
}

// ---------------------------------------------------------------------------
// Driver

/// A reply being delivered: parts already sent survive a retry of the same
/// message (stable `client_id`s, nanobot's `_DeliveryState`).
struct Delivery {
    id: String,
    done: HashSet<String>,
    keys: HashMap<String, [u8; 16]>,
}

#[derive(Default)]
struct StreamState {
    /// Bytes of the streamed text already sent as blocks.
    sent: usize,
    blocks: u32,
    live_off: bool,
}

#[derive(Default)]
struct State {
    token: String,
    base_url: String,
    buf: String,
    poll_timeout: u64,
    ctx_tokens: HashMap<String, String>,
    ctx_at: HashMap<String, Instant>,
    tickets: HashMap<String, TypingTicket>,
    send_counts: HashMap<String, u32>,
    seen: VecDeque<String>,
    seen_set: HashSet<String>,
    /// What of it lies behind `buf`.
    handled: Vec<String>,
    auth_expired: bool,
    replaced_hash: String,
    deferred: HashMap<String, Vec<(u64, Outbound)>>,
    hints: HashMap<String, Vec<String>>,
    deliveries: VecDeque<(u64, Delivery)>,
    streams: HashMap<String, StreamState>,
}

impl State {
    /// A message was handed on: when it comes again it is left alone.
    fn remember(&mut self, id: String) {
        self.handled.push(id.clone());
        self.seen_set.insert(id.clone());
        self.seen.push_back(id);
        while self.seen.len() > 1000 {
            if let Some(old) = self.seen.pop_front() {
                self.seen_set.remove(&old);
            }
        }
    }
}

pub struct Weixin {
    ctx: ChannelContext,
    s: Settings,
    config_token: String,
    st: Mutex<State>,
    typing: Mutex<HashMap<String, AbortHandle>>,
}

fn delivery_key(msg: &Outbound) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&msg.target.chat_id, &msg.text, &msg.media, format!("{:?}", msg.kind)).hash(&mut h);
    h.finish()
}

/// What a message is known by when it comes again.
fn message_id(msg: &Value) -> String {
    match msg.get("message_id").or_else(|| msg.get("seq")) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => format!("{}_{}", str_field(msg, "from_user_id"), msg.get("create_time_ms").map(Value::to_string).unwrap_or_default()),
    }
}

fn client_id(delivery: &str, part: &str) -> String {
    format!("punibot-{}", &crypto::sha256_hex(format!("{delivery}:{part}").as_bytes())[..20])
}

impl Weixin {
    fn new(ctx: ChannelContext) -> Self {
        let s = Settings::from_ctx(&ctx);
        let config_token = ctx.str("token");
        let acc = load_account(&s.state_dir);
        let mut st = State { poll_timeout: s.poll_timeout, base_url: s.base_url.clone(), ..Default::default() };
        // The saved state belongs to the configured token, or replaced it
        // through a QR sign-in that has not reached the config yet.
        let replaced = !config_token.is_empty() && acc.replaced_config_token_sha256 == crypto::sha256_hex(config_token.as_bytes());
        let use_saved = !acc.token.trim().is_empty() && (config_token.is_empty() || acc.token == config_token || replaced);
        st.token = config_token.clone();
        if use_saved {
            st.token = acc.token.clone();
            st.buf = acc.get_updates_buf;
            st.ctx_tokens = acc.context_tokens.into_iter().filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty()).collect();
            st.tickets = acc.typing_tickets;
            for id in acc.handled {
                st.remember(id);
            }
            st.replaced_hash = acc.replaced_config_token_sha256;
            if !acc.base_url.is_empty() && !s.base_url_set {
                st.base_url = acc.base_url.trim_end_matches('/').to_string();
            }
        }
        Self { ctx, s, config_token, st: Mutex::new(st), typing: Mutex::default() }
    }

    fn token(&self) -> String {
        self.st.lock().unwrap().token.clone()
    }

    /// Write `account.json`, unless a newer sign-in already replaced our
    /// token there (nanobot's guard against stale snapshots).
    fn save_state(&self) {
        let dir = &self.s.state_dir;
        let persisted = load_account(dir);
        let acc = {
            let st = self.st.lock().unwrap();
            let ours_from_config = !self.config_token.is_empty()
                && st.token == self.config_token
                && persisted.replaced_config_token_sha256 != crypto::sha256_hex(self.config_token.as_bytes());
            if !persisted.token.is_empty() && persisted.token != st.token && !ours_from_config {
                return;
            }
            Account {
                token: st.token.clone(),
                get_updates_buf: st.buf.clone(),
                context_tokens: st.ctx_tokens.clone(),
                typing_tickets: st.tickets.clone(),
                base_url: st.base_url.clone(),
                replaced_config_token_sha256: st.replaced_hash.clone(),
                handled: st.handled.clone(),
            }
        };
        write_account(dir, &acc);
    }

    async fn post(&self, endpoint: &str, body: Value, timeout: Duration) -> Result<Value, ApiError> {
        let (base, token) = {
            let st = self.st.lock().unwrap();
            (st.base_url.clone(), st.token.clone())
        };
        post(&self.ctx.http, &base, endpoint, body, &token, &self.s.route_tag, timeout, true).await
    }

    /// `notifystart` / `notifystop`; failures only logged (nanobot).
    async fn notify(&self, action: &str) -> Result<(), ApiError> {
        let r = self.post(&format!("ilink/bot/msg/notify{action}"), json!({}), CONFIG_TIMEOUT).await.and_then(|d| check(&d));
        if let Err(e) = &r {
            eprintln!("weixin: notify{action} failed (ignored): {e}");
        }
        r
    }

    /// After a stale-token answer: adopt a token a QR sign-in saved since.
    fn reload_replacement_token(&self) -> bool {
        let acc = load_account(&self.s.state_dir);
        let mut st = self.st.lock().unwrap();
        if acc.token.trim().is_empty() || acc.token == st.token {
            return false;
        }
        if !self.config_token.is_empty() && acc.replaced_config_token_sha256 != crypto::sha256_hex(self.config_token.as_bytes()) {
            return false;
        }
        st.token = acc.token;
        st.buf = acc.get_updates_buf;
        st.auth_expired = false;
        true
    }

    async fn poll_once(self: &Arc<Self>) -> Result<(), ApiError> {
        let (buf, timeout) = {
            let st = self.st.lock().unwrap();
            (st.buf.clone(), st.poll_timeout)
        };
        let data = self.post("ilink/bot/getupdates", json!({ "get_updates_buf": buf }), Duration::from_secs(timeout + 10)).await?;
        check(&data)?;
        let ms = int_field(&data, "longpolling_timeout_ms");
        if ms > 0 {
            self.st.lock().unwrap().poll_timeout = (ms as u64 / 1000).max(5);
        }
        // This can end at any message (the channel stops during a long download):
        // so the place moves on last, and until then it is known which were handed on.
        for msg in data.get("msgs").and_then(Value::as_array).into_iter().flatten() {
            let id = message_id(msg);
            if self.st.lock().unwrap().seen_set.contains(&id) {
                continue;
            }
            self.process_message(msg, &id).await;
            self.st.lock().unwrap().remember(id);
            self.save_state();
        }
        let new_buf = str_field(&data, "get_updates_buf");
        if !new_buf.is_empty() {
            {
                let mut st = self.st.lock().unwrap();
                st.buf = new_buf.to_string();
                st.handled.clear();
            }
            self.save_state();
        }
        Ok(())
    }

    async fn process_message(self: &Arc<Self>, msg: &Value, msg_id: &str) {
        if int_field(msg, "message_type") == MESSAGE_TYPE_BOT {
            return;
        }
        let from = str_field(msg, "from_user_id").to_string();
        if from.is_empty() {
            return;
        }
        let ctx_token = str_field(msg, "context_token").to_string();
        let is_dm = !from.ends_with("@chatroom");
        let me: Arc<dyn Channel> = self.clone();

        if !self.ctx.is_allowed(&from) {
            // Unknown sender: a pairing reply needs the context token; keep
            // it only for that reply (nanobot does the same).
            if !is_dm || ctx_token.is_empty() {
                return;
            }
            let prev = {
                let mut st = self.st.lock().unwrap();
                (st.ctx_tokens.insert(from.clone(), ctx_token), st.ctx_at.insert(from.clone(), Instant::now()))
            };
            let inbound = Inbound { sender_id: from.clone(), chat_id: from.clone(), is_dm: true, authorized: Some(false), ..Default::default() };
            self.ctx.receive(me, inbound).await;
            let mut st = self.st.lock().unwrap();
            match prev.0 {
                Some(t) => st.ctx_tokens.insert(from.clone(), t),
                None => st.ctx_tokens.remove(&from),
            };
            match prev.1 {
                Some(t) => st.ctx_at.insert(from.clone(), t),
                None => st.ctx_at.remove(&from),
            };
            return;
        }

        if !ctx_token.is_empty() {
            {
                let mut st = self.st.lock().unwrap();
                let previous = st.ctx_tokens.insert(from.clone(), ctx_token.clone());
                st.ctx_at.insert(from.clone(), Instant::now());
                if previous.as_deref() != Some(ctx_token.as_str()) {
                    st.send_counts.insert(ctx_token.clone(), 0);
                }
            }
            self.save_state();
            self.retry_deferred(&from).await;
        }

        let items: Vec<Value> = msg.get("item_list").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut parts: Vec<String> = Vec::new();
        let mut media: Vec<PathBuf> = Vec::new();
        let mut top_level_media = false;
        for item in &items {
            let t = int_field(item, "type");
            if t == ITEM_TEXT {
                let text = item.pointer("/text_item/text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                let quoted = item.get("ref_msg").filter(|r| !r.is_null());
                let ref_is_media = quoted.and_then(|r| r.get("message_item")).is_some_and(|i| is_media_type(int_field(i, "type")));
                match quoted.filter(|_| !ref_is_media).and_then(quote_prefix) {
                    Some(q) => parts.push(with_quote(&q, text)),
                    None => parts.push(text.to_string()),
                }
            } else if is_media_type(t) {
                let (kind, key) = media_kind(t);
                let typed = item.get(key).cloned().unwrap_or(Value::Null);
                if t == ITEM_VOICE {
                    let said = str_field(&typed, "text");
                    if !said.is_empty() {
                        parts.push(format!("[voice] {said}"));
                        continue;
                    }
                }
                top_level_media |= has_locator(typed.get("media"));
                let name = (t == ITEM_FILE).then(|| typed.get("file_name").and_then(Value::as_str).unwrap_or("unknown").to_string());
                match self.download_media(&typed, kind, name.as_deref()).await {
                    Some(p) => {
                        if let Some(n) = &name {
                            parts.push(format!("[file: {n}]"));
                        }
                        media.push(p);
                    }
                    None => parts.push(match &name {
                        Some(n) => format!("[file: {n}]"),
                        None => format!("[{kind}]"),
                    }),
                }
            }
        }
        // No media of its own: try the quoted message's media. (`/stop` needs none,
        // and does not wait for it.)
        if media.is_empty() && !top_level_media && !parts.first().is_some_and(|p| is_bare_command(p)) {
            let quoted = items
                .iter()
                .filter(|i| int_field(i, "type") == ITEM_TEXT)
                .filter_map(|i| i.pointer("/ref_msg/message_item"))
                .find(|m| is_media_type(int_field(m, "type")));
            if let Some(q) = quoted {
                let t = int_field(q, "type");
                let (kind, key) = media_kind(t);
                let typed = q.get(key).cloned().unwrap_or(Value::Null);
                let name = (t == ITEM_FILE).then(|| typed.get("file_name").and_then(Value::as_str).unwrap_or("unknown").to_string());
                if let Some(p) = self.download_media(&typed, kind, name.as_deref()).await {
                    parts.push(match &name {
                        Some(n) => format!("[file: {n}]"),
                        None => format!("[{kind}]"),
                    });
                    media.push(p);
                }
            }
        }
        let text = parts.join("\n");
        if text.is_empty() && media.is_empty() {
            return;
        }
        let inbound = Inbound {
            sender_id: from.clone(),
            chat_id: from.clone(),
            text,
            media,
            is_dm,
            meta: json!({ "message_id": msg_id }),
            ..Default::default()
        };
        self.ctx.receive(me, inbound).await;
    }

    /// Download and decrypt one media item (nanobot's `_download_media_item`).
    async fn download_media(&self, typed: &Value, kind: &str, file_name: Option<&str>) -> Option<PathBuf> {
        let media = typed.get("media")?;
        let eqp = str_field(media, "encrypt_query_param");
        let full = str_field(media, "full_url").trim();
        if eqp.is_empty() && full.is_empty() {
            return None;
        }
        // `image_item.aeskey` is hex; `media.aes_key` is base64.
        let hex_key = str_field(typed, "aeskey");
        let b64_key = str_field(media, "aes_key");
        let key: Option<[u8; 16]> = if !hex_key.is_empty() {
            Some(crypto::key_from_hex(hex_key)?)
        } else if !b64_key.is_empty() {
            match crypto::parse_aes_key(b64_key) {
                Ok(k) => Some(k),
                Err(e) => {
                    eprintln!("weixin: {e}; keeping the data as downloaded");
                    None
                }
            }
        } else {
            None
        };
        if kind != "image" && hex_key.is_empty() && b64_key.is_empty() {
            return None;
        }
        let fallback = (!eqp.is_empty()).then(|| format!("{}/download?encrypted_query_param={}", self.s.cdn_base, urlencoding::encode(eqp)));
        let mut candidates: Vec<(bool, String)> = Vec::new();
        if !full.is_empty() {
            candidates.push((true, full.to_string()));
        }
        if let Some(f) = fallback.filter(|f| f != full) {
            candidates.push((false, f));
        }
        let mut data = Vec::new();
        for (i, (is_full, url)) in candidates.iter().enumerate() {
            match fetch_bytes(&self.ctx.http, url).await {
                Ok(d) => {
                    data = d;
                    break;
                }
                Err(e) if *is_full && i + 1 < candidates.len() && e.retryable() => {
                    eprintln!("weixin: media download via full_url failed ({e}); trying encrypt_query_param");
                }
                Err(e) => {
                    eprintln!("weixin: media download failed: {e}");
                    return None;
                }
            }
        }
        if let (Some(k), false) = (key, data.is_empty()) {
            data = crypto::aes_ecb_decrypt(&data, &k).map_err(|e| eprintln!("weixin: cannot decrypt media: {e}")).ok()?;
        }
        if data.is_empty() {
            return None;
        }
        let ext = match kind {
            "image" => ".jpg",
            "voice" => ".silk",
            "video" => ".mp4",
            _ => "",
        };
        let name = file_name.map(str::to_string).unwrap_or_else(|| format!("{kind}_{}{ext}", now_s() as u64));
        util::save_bytes(&self.ctx.media_dir(), &name, &data).map_err(|e| eprintln!("weixin: {e}")).ok()
    }

    // -- outbound ------------------------------------------------------------

    /// The context token to reply with, refreshed with `getconfig` when
    /// older than a minute.
    async fn context_token(&self, chat: &str) -> String {
        let (token, fresh) = {
            let st = self.st.lock().unwrap();
            let token = st.ctx_tokens.get(chat).cloned().unwrap_or_default();
            (token, st.ctx_at.get(chat).is_some_and(|t| t.elapsed() < CONTEXT_TOKEN_MAX_AGE))
        };
        if token.is_empty() || fresh {
            return token;
        }
        let body = json!({ "ilink_user_id": chat, "context_token": token });
        let data = match self.post("ilink/bot/getconfig", body, CONFIG_TIMEOUT).await {
            Ok(d) if check(&d).is_ok() => d,
            Ok(d) => {
                eprintln!("weixin: getconfig for {chat} returned {}", check(&d).err().map(|e| e.to_string()).unwrap_or_default());
                return token;
            }
            Err(e) => {
                eprintln!("weixin: getconfig for {chat} failed: {e}");
                return token;
            }
        };
        let new = str_field(&data, "context_token");
        if new.is_empty() || new == token {
            return token;
        }
        {
            let mut st = self.st.lock().unwrap();
            st.ctx_tokens.insert(chat.to_string(), new.to_string());
            st.ctx_at.insert(chat.to_string(), Instant::now());
        }
        self.save_state();
        new.to_string()
    }

    /// nanobot's local safety budget per context token.
    fn ensure_budget(&self, ctx_token: &str, reserve: u32) -> Result<(), ApiError> {
        let used = self.st.lock().unwrap().send_counts.get(ctx_token).copied().unwrap_or(0);
        if used + 1 + reserve <= self.s.budget {
            return Ok(());
        }
        Err(ApiError::quota("local safety budget exhausted for this context token; wait for the user to send another message"))
    }

    async fn send_item(&self, to: &str, item: Value, ctx_token: &str, client_id: &str, run_id: &str, reserve: u32) -> Result<(), ApiError> {
        self.ensure_budget(ctx_token, reserve)?;
        let mut msg = json!({
            "from_user_id": "",
            "to_user_id": to,
            "client_id": client_id,
            "message_type": MESSAGE_TYPE_BOT,
            "message_state": MESSAGE_STATE_FINISH,
            "item_list": [item],
        });
        if !ctx_token.is_empty() {
            msg["context_token"] = json!(ctx_token);
        }
        if !run_id.is_empty() {
            msg["run_id"] = json!(run_id);
        }
        let data = self.post("ilink/bot/sendmessage", json!({ "msg": msg }), API_TIMEOUT).await?;
        check(&data)?;
        if !ctx_token.is_empty() {
            *self.st.lock().unwrap().send_counts.entry(ctx_token.to_string()).or_default() += 1;
        }
        Ok(())
    }

    async fn send_text(&self, to: &str, text: &str, ctx_token: &str, client_id: &str, run_id: &str, reserve: u32) -> Result<(), ApiError> {
        self.send_item(to, json!({ "type": ITEM_TEXT, "text_item": { "text": text } }), ctx_token, client_id, run_id, reserve).await
    }

    /// Upload a file to the CDN (AES-128-ECB) and send it as its own
    /// message (nanobot's `_send_media_file`).
    async fn send_media(&self, to: &str, path: &Path, ctx_token: &str, client_id: &str, file_key: &str, key: &[u8; 16]) -> Result<(), ApiError> {
        let unread = |e: std::io::Error| ApiError::other(format!("cannot be read: {e}"));
        let meta = std::fs::metadata(path).map_err(unread)?;
        if !meta.is_file() {
            return Err(ApiError::other("it is not a file"));
        } else if meta.len() > MAX_MEDIA_BYTES {
            return Err(ApiError::other(too_large(MAX_MEDIA_BYTES, "WeChat")));
        }
        self.ensure_budget(ctx_token, 0)?;
        let raw = std::fs::read(path).map_err(unread)?;
        let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        let (upload_type, item_type, item_key) = if IMAGE_EXTS.contains(&ext.as_str()) {
            (1, ITEM_IMAGE, "image_item")
        } else if VIDEO_EXTS.contains(&ext.as_str()) {
            (2, ITEM_VIDEO, "video_item")
        } else if VOICE_EXTS.contains(&ext.as_str()) {
            (4, ITEM_VOICE, "voice_item")
        } else {
            (3, ITEM_FILE, "file_item")
        };
        let padded = (raw.len() + 1).div_ceil(16) * 16;
        let key_hex = crypto::hex(key);
        let body = json!({
            "filekey": file_key,
            "media_type": upload_type,
            "to_user_id": to,
            "rawsize": raw.len(),
            "rawfilemd5": crypto::md5_hex(&raw),
            "filesize": padded,
            "no_need_thumb": true,
            "aeskey": key_hex,
        });
        let up = self.post("ilink/bot/getuploadurl", body, API_TIMEOUT).await?;
        check(&up)?;
        let full = str_field(&up, "upload_full_url").trim();
        let param = str_field(&up, "upload_param");
        let url = if !full.is_empty() {
            full.to_string()
        } else if !param.is_empty() {
            format!("{}/upload?encrypted_query_param={}&filekey={}", self.s.cdn_base, urlencoding::encode(param), urlencoding::encode(file_key))
        } else {
            return Err(ApiError::other("getuploadurl returned no upload URL"));
        };
        let resp = self
            .ctx
            .http
            .post(url)
            .header("Content-Type", "application/octet-stream")
            .body(crypto::aes_ecb_encrypt(&raw, key))
            .timeout(Duration::from_secs(120))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(ApiError::Http(resp.status().as_u16()));
        }
        let download_param = resp.headers().get("x-encrypted-param").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if download_param.is_empty() {
            return Err(ApiError::other("CDN upload response has no x-encrypted-param header"));
        }
        // The message carries the hex key, base64-encoded.
        let mut item = json!({ "media": {
            "encrypt_query_param": download_param,
            "aes_key": base64::engine::general_purpose::STANDARD.encode(key_hex.as_bytes()),
            "encrypt_type": 1,
        }});
        match item_type {
            ITEM_IMAGE => item["mid_size"] = json!(padded),
            ITEM_VIDEO => item["video_size"] = json!(padded),
            ITEM_FILE => {
                item["file_name"] = json!(path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
                item["len"] = json!(raw.len().to_string());
            }
            _ => {}
        }
        self.send_item(to, json!({ "type": item_type, item_key: item }), ctx_token, client_id, "", 0).await
    }

    /// The delivery record for `key` (created when missing): its id.
    fn delivery(&self, key: u64) -> String {
        let mut st = self.st.lock().unwrap();
        if let Some((_, d)) = st.deliveries.iter().find(|(k, _)| *k == key) {
            return d.id.clone();
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        st.deliveries.push_back((key, Delivery { id: id.clone(), done: HashSet::new(), keys: HashMap::new() }));
        while st.deliveries.len() > 256 {
            st.deliveries.pop_front();
        }
        id
    }

    fn with_delivery<R>(&self, key: u64, f: impl FnOnce(&mut Delivery) -> R) -> Option<R> {
        let mut st = self.st.lock().unwrap();
        st.deliveries.iter_mut().find(|(k, _)| *k == key).map(|(_, d)| f(d))
    }

    async fn flush_hints(&self, chat: &str) {
        let Some(hints) = self.st.lock().unwrap().hints.remove(chat) else { return };
        let token = self.context_token(chat).await;
        if token.is_empty() {
            eprintln!("weixin: dropped {} tool hint(s) for {chat}: no context token", hints.len());
            return;
        }
        let cid = format!("punibot-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        if let Err(e) = self.send_text(chat, &hints.join("\n\n"), &token, &cid, "", 0).await {
            eprintln!("weixin: tool hints not sent: {e}");
        }
    }

    /// Files, then the words. Returns the files that could not go, and why. When
    /// nobody waits to hear that (`!heard`), a line in the chat says it.
    async fn deliver_parts(&self, msg: &Outbound, key: u64, delivery: &str, heard: bool) -> Result<Vec<(PathBuf, String)>, ApiError> {
        let mut left_out = Vec::new();
        let chat = msg.target.chat_id.as_str();
        let token = self.context_token(chat).await;
        if token.is_empty() {
            return Err(ApiError::quota(format!("no context token for {chat}")));
        }
        let done = |part: &str| self.with_delivery(key, |d| d.done.contains(part)).unwrap_or(false);
        let mark = |part: &str| {
            self.with_delivery(key, |d| d.done.insert(part.to_string()));
        };
        for (i, path) in msg.media.iter().enumerate() {
            let part = format!("media:{i}");
            if done(&part) {
                continue;
            }
            let aes = self.with_delivery(key, |d| *d.keys.entry(part.clone()).or_insert_with(crypto::random_bytes::<16>)).unwrap_or_else(crypto::random_bytes::<16>);
            let file_key = crypto::sha256_hex(format!("{delivery}:{part}:file").as_bytes())[..32].to_string();
            let mut tries = 0;
            let sent = loop {
                match self.send_media(chat, path, &token, &client_id(delivery, &part), &file_key, &aes).await {
                    Err(e) if e.retryable() && tries < 2 => {
                        tries += 1;
                        tokio::time::sleep(Duration::from_secs(tries)).await;
                    }
                    r => break r,
                }
            };
            match sent {
                Ok(()) => {}
                Err(e) if matches!(e.kind(), Kind::Quota | Kind::Auth) => return Err(e),
                Err(e) if heard => {
                    // (Not done: should the message have to wait, it is tried again then.)
                    left_out.push((path.clone(), e.to_string()));
                    continue;
                }
                Err(e) => {
                    eprintln!("weixin: media {} not sent: {e}", path.display());
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    self.send_text(chat, &format!("[Failed to send: {name}]"), &token, &client_id(delivery, &format!("{part}:fallback")), "", 0).await?;
                }
            }
            mark(&part);
        }
        for (i, chunk) in split_weixin_message(&msg.text, MAX_MESSAGE_LEN).iter().enumerate() {
            let part = format!("text:{i}");
            if done(&part) {
                continue;
            }
            self.send_text(chat, chunk, &token, &client_id(delivery, &part), "", 0).await?;
            mark(&part);
        }
        Ok(left_out)
    }

    /// Send a message; with `defer`, a reply the context quota refuses is
    /// kept and sent after the user's next message (at most 3 per chat). Returns
    /// the files the message went without.
    async fn deliver(&self, msg: &Outbound, defer: bool) -> Result<Vec<(PathBuf, String)>, ApiError> {
        let chat = msg.target.chat_id.clone();
        {
            let mut st = self.st.lock().unwrap();
            if st.token.is_empty() {
                return Err(ApiError::other(NOT_SIGNED_IN));
            }
            if st.auth_expired {
                return Err(ApiError::Api { kind: Kind::Auth, code: ERR_STALE_TOKEN, msg: AUTH_EXPIRED.into(), retryable: false });
            }
            match msg.kind {
                OutKind::ToolHint => {
                    if self.s.send_tool_hints && !msg.text.trim().is_empty() {
                        st.hints.entry(chat).or_default().push(msg.text.trim().to_string());
                    }
                    return Ok(Vec::new());
                }
                OutKind::Progress if !self.s.send_progress => return Ok(Vec::new()),
                _ => {}
            }
        }
        if msg.text.trim().is_empty() && msg.media.is_empty() {
            return Ok(Vec::new());
        }
        self.flush_hints(&chat).await;
        let key = delivery_key(msg);
        let delivery = self.delivery(key);
        let result = self.deliver_parts(msg, key, &delivery, defer).await;
        let mut st = self.st.lock().unwrap();
        match &result {
            Ok(_) => st.deliveries.retain(|(k, _)| *k != key),
            Err(e) if e.kind() == Kind::Quota && defer && msg.kind != OutKind::Progress => {
                let pending = st.deferred.entry(chat.clone()).or_default();
                pending.retain(|(k, _)| *k != key);
                pending.push((key, msg.clone()));
                if pending.len() > MAX_DEFERRED_PER_CHAT {
                    pending.remove(0);
                    eprintln!("weixin: dropped the oldest deferred reply for {chat}");
                }
            }
            Err(e) if e.kind() == Kind::Auth => st.auth_expired = true,
            Err(_) => {}
        }
        result
    }

    /// The user wrote again: send replies the quota held back.
    async fn retry_deferred(&self, chat: &str) {
        let Some(pending) = self.st.lock().unwrap().deferred.remove(chat) else { return };
        let mut iter = pending.into_iter();
        while let Some((key, msg)) = iter.next() {
            match self.deliver(&msg, false).await {
                Ok(_) => {}
                Err(e) if e.kind() == Kind::Quota => {
                    let mut st = self.st.lock().unwrap();
                    let slot = st.deferred.entry(chat.to_string()).or_default();
                    let mut back: Vec<(u64, Outbound)> = std::iter::once((key, msg)).chain(iter).collect();
                    back.append(slot);
                    *slot = back;
                    return;
                }
                Err(e) => eprintln!("weixin: deferred reply to {chat} dropped: {e}"),
            }
        }
    }

    // -- typing --------------------------------------------------------------

    /// The typing ticket for a user, cached like nanobot (random refresh
    /// within a day; backoff after failures).
    async fn typing_ticket(&self, user: &str, ctx_token: &str) -> String {
        let now = now_s();
        let entry = self.st.lock().unwrap().tickets.get(user).cloned();
        if let Some(e) = &entry {
            if now < e.next_fetch_at {
                return e.ticket.clone();
            }
        }
        let body = json!({ "ilink_user_id": user, "context_token": if ctx_token.is_empty() { Value::Null } else { json!(ctx_token) } });
        let fetched = match self.post("ilink/bot/getconfig", body, CONFIG_TIMEOUT).await {
            Ok(d) if check(&d).is_ok() => Some(str_field(&d, "typing_ticket").to_string()),
            _ => None,
        };
        let mut st = self.st.lock().unwrap();
        if let Some(ticket) = fetched {
            st.tickets.insert(
                user.to_string(),
                TypingTicket { ticket: ticket.clone(), ever_succeeded: true, next_fetch_at: now + rand_unit() * TYPING_TICKET_TTL_S, retry_delay_s: CONFIG_RETRY_INITIAL_S },
            );
            return ticket;
        }
        match st.tickets.get_mut(user) {
            Some(e) => {
                e.retry_delay_s = (e.retry_delay_s.max(CONFIG_RETRY_INITIAL_S) * 2.0).min(CONFIG_RETRY_MAX_S);
                e.next_fetch_at = now + e.retry_delay_s;
                e.ticket.clone()
            }
            None => {
                st.tickets.insert(
                    user.to_string(),
                    TypingTicket { ticket: String::new(), ever_succeeded: false, next_fetch_at: now + CONFIG_RETRY_INITIAL_S, retry_delay_s: CONFIG_RETRY_INITIAL_S },
                );
                String::new()
            }
        }
    }

    async fn send_typing(&self, user: &str, ticket: &str, status: i64) -> Result<(), ApiError> {
        if ticket.is_empty() {
            return Ok(());
        }
        let body = json!({ "ilink_user_id": user, "typing_ticket": ticket, "status": status });
        check(&self.post("ilink/bot/sendtyping", body, CONFIG_TIMEOUT).await?)
    }

    fn stop_typing_task(&self, chat: &str) {
        if let Some(h) = self.typing.lock().unwrap().remove(chat) {
            h.abort();
        }
    }
}

#[async_trait]
impl Channel for Weixin {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        if self.token().is_empty() {
            return Err(NOT_SIGNED_IN.into());
        }
        if self.notify("start").await.is_ok() {
            self.ctx.set_connected(Some("WeChat".into()));
        }
        let mut failures = 0u32;
        let result = loop {
            let r = tokio::select! {
                r = self.poll_once() => r,
                _ = stop.wait() => break Ok(()),
            };
            match r {
                Ok(()) => {
                    failures = 0;
                    self.ctx.set_connected(Some("WeChat".into()));
                }
                Err(ApiError::Network { timeout: true, .. }) => continue,
                Err(e) if e.kind() == Kind::Auth => {
                    if self.reload_replacement_token() {
                        let _ = self.notify("start").await;
                        continue;
                    }
                    self.st.lock().unwrap().auth_expired = true;
                    break Err(AUTH_EXPIRED.to_string());
                }
                Err(e) => {
                    let err = format!("getupdates failed: {e}");
                    eprintln!("weixin: {err}");
                    self.ctx.set_reconnecting(&err);
                    failures += 1;
                    let wait = if failures >= MAX_CONSECUTIVE_FAILURES {
                        failures = 0;
                        BACKOFF_DELAY
                    } else {
                        RETRY_DELAY
                    };
                    if !stop.sleep(wait).await {
                        break Ok(());
                    }
                }
            }
        };
        for (_, h) in self.typing.lock().unwrap().drain() {
            h.abort();
        }
        // (First of all: the channel that comes after this one is at work already,
        // and must not find its own place overwritten.)
        self.save_state();
        if result.is_ok() {
            let _ = self.notify("stop").await;
        }
        result
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        match self.deliver(msg, true).await {
            Ok(left_out) if left_out.is_empty() => Ok(()),
            Ok(left_out) => {
                let files: Vec<(&Path, String)> = left_out.iter().map(|(p, why)| (p.as_path(), why.clone())).collect();
                Err(SendError::without_files(&files, !msg.text.trim().is_empty() || files.len() < msg.media.len()))
            }
            Err(e) if e.kind() == Kind::Quota => Err(SendError::fatal(format!(
                "WeChat can only reply after the user writes again ({e}); the reply is kept and sent then"
            ))),
            Err(e) if e.kind() == Kind::Auth => Err(SendError::fatal(AUTH_EXPIRED)),
            Err(e) => Err(e.to_send_error()),
        }
    }

    /// Optional block streaming (`blockStreaming`): every block is its own
    /// WeChat message, so it is off by default.
    fn streaming(&self) -> bool {
        self.s.block_streaming
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let chat = target.chat_id.as_str();
        let skey = format!("{chat}:{stream_id}");
        let (sent, blocks, off) = {
            let mut st = self.st.lock().unwrap();
            let s = st.streams.entry(skey.clone()).or_default();
            (s.sent, s.blocks, s.live_off)
        };
        let rest = text.get(sent..).unwrap_or("");
        if done {
            let out = Outbound::text(target.clone(), rest.trim(), OutKind::Answer);
            let r = if out.text.is_empty() {
                self.flush_hints(chat).await;
                Ok(())
            } else {
                self.send(&out).await
            };
            if r.is_ok() {
                self.st.lock().unwrap().streams.remove(&skey);
            }
            return r;
        }
        if off || blocks + 1 >= self.s.block_max || rest.chars().count() < self.s.block_min {
            return Ok(());
        }
        let chars: Vec<char> = rest.chars().take(self.s.block_min).collect();
        let cut_chars = cut_point(&chars);
        let cut: usize = chars[..cut_chars].iter().map(|c| c.len_utf8()).sum();
        let piece = &rest[..cut];
        if open_fence(piece).is_some() {
            return Ok(()); // wait until the code block is closed
        }
        let Some(block) = split_weixin_message(piece, 0).into_iter().next() else { return Ok(()) };
        let token = self.context_token(chat).await;
        if token.is_empty() {
            return Ok(());
        }
        let run_id = crypto::sha256_hex(skey.as_bytes())[..32].to_string();
        let cid = client_id(&format!("stream-{skey}"), &format!("block:{blocks}"));
        let r = self.send_text(chat, &block, &token, &cid, &run_id, 1).await;
        let mut st = self.st.lock().unwrap();
        let s = st.streams.entry(skey).or_default();
        match r {
            Ok(()) => {
                s.sent = sent + cut;
                s.blocks += 1;
                Ok(())
            }
            Err(e) if e.kind() == Kind::Quota => {
                s.live_off = true;
                Ok(())
            }
            Err(e) => Err(e.to_send_error()),
        }
    }

    async fn stream_discard(&self, target: &Target, stream_id: &str) {
        self.st.lock().unwrap().streams.remove(&format!("{}:{stream_id}", target.chat_id));
    }

    async fn turn_started(&self, target: &Target) {
        let chat = target.chat_id.clone();
        self.stop_typing_task(&chat);
        let token = self.st.lock().unwrap().ctx_tokens.get(&chat).cloned().unwrap_or_default();
        let ticket = self.typing_ticket(&chat, &token).await;
        if ticket.is_empty() || self.send_typing(&chat, &ticket, 1).await.is_err() {
            return;
        }
        // Keep the indicator alive (it fades after a few seconds).
        let (http, base, tok, tag) = {
            let st = self.st.lock().unwrap();
            (self.ctx.http.clone(), st.base_url.clone(), st.token.clone(), self.s.route_tag.clone())
        };
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(TYPING_KEEPALIVE).await;
                let body = json!({ "ilink_user_id": chat, "typing_ticket": ticket, "status": 1 });
                let _ = post(&http, &base, "ilink/bot/sendtyping", body, &tok, &tag, CONFIG_TIMEOUT, true).await;
            }
        });
        if let Some(old) = self.typing.lock().unwrap().insert(target.chat_id.clone(), task.abort_handle()) {
            old.abort();
        }
    }

    async fn turn_finished(&self, target: &Target) {
        let chat = target.chat_id.as_str();
        self.stop_typing_task(chat);
        self.flush_hints(chat).await;
        let ticket = self.st.lock().unwrap().tickets.get(chat).map(|t| t.ticket.clone()).unwrap_or_default();
        let _ = self.send_typing(chat, &ticket, 2).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_code_and_escapes_brackets() {
        let s = sanitize("a <b> ~~x~~ ![img](u) `<k>`\n##### Head\n```\n<tag>\n```");
        assert_eq!(s, "a ＜b＞ x  `<k>`\nHead\n```\n<tag>\n```");
    }

    #[test]
    fn split_follows_nanobot() {
        assert!(split_weixin_message("   ", 1800).is_empty());
        assert_eq!(split_weixin_message("short", 1800), vec!["short"]);
        let para = "word ".repeat(100);
        let text = format!("{para}\n\n{para}\n\n{para}");
        let parts = split_weixin_message(&text, 600);
        assert!(parts.len() >= 3);
        assert!(parts.iter().all(|p| p.chars().count() <= 600));
        // Code fences are closed and reopened.
        let code = (0..80).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let parts = split_weixin_message(&format!("```\n{code}\n```"), 200);
        assert!(parts.len() > 1);
        for p in &parts {
            assert_eq!(p.matches("```").count() % 2, 0, "{p}");
        }
        assert!(parts[1].starts_with("```\n"));
        // CJK sentence marks are cut points.
        let cjk = "你好。".repeat(30);
        let parts = split_weixin_message(&cjk, 50);
        assert!(parts.iter().all(|p| p.ends_with('。') && p.chars().count() <= 50), "{parts:?}");
        // What just fits is one message.
        assert_eq!(split_weixin_message(&"x ".repeat(100), 199).len(), 1);
    }

    /// A long program goes on behind a cut as it was: its language, its indentation,
    /// and what follows it is no code.
    #[test]
    fn code_goes_on_behind_a_cut() {
        let code: String = (0..150).map(|i| format!("    if x == {i}:\n        y = \"<{i}>\"\n")).collect();
        let parts = split_weixin_message(&format!("Chạy thử:\n\n```python\n{code}```\n\nGõ ```python a.py``` để chạy.\n{}", "Xong rồi. ".repeat(200)), MAX_MESSAGE_LEN);
        assert!(parts.len() > 3 && parts.iter().all(|p| p.chars().count() <= MAX_MESSAGE_LEN), "{parts:?}");
        let blocks: Vec<&str> = parts.iter().filter_map(|p| p.split_once("```python\n")).map(|(_, b)| b.split("\n```").next().unwrap()).collect();
        assert_eq!(blocks.join("\n"), code.trim_end());
        assert!(!parts.last().unwrap().contains('`'), "{parts:?}");
    }

    #[test]
    fn api_errors() {
        assert!(check(&json!({ "ret": 0 })).is_ok());
        assert_eq!(check(&json!({ "ret": -14 })).unwrap_err().kind(), Kind::Auth);
        assert_eq!(check(&json!({ "errcode": "-2" })).unwrap_err().kind(), Kind::Quota);
        let e = check(&json!({ "ret": 1, "errmsg": "bad" })).unwrap_err();
        assert_eq!((e.kind(), e.retryable()), (Kind::Other, false));
        assert!(ApiError::Http(503).retryable() && ApiError::Http(429).retryable() && !ApiError::Http(404).retryable());
    }

    #[test]
    fn quotes() {
        let r = json!({ "title": "T", "message_item": { "type": 1, "text_item": { "text": "old" } } });
        assert_eq!(quote_prefix(&r).unwrap(), "[引用: T | old]");
        assert!(quote_prefix(&json!({})).is_none());
    }

    #[test]
    fn client_version_and_ids() {
        assert_eq!(CLIENT_VERSION, 132102);
        let a = client_id("d", "text:0");
        assert_eq!(a, client_id("d", "text:0"));
        assert!(a.starts_with("punibot-") && a.len() == 28);
        assert_ne!(a, client_id("d", "text:1"));
    }
}
