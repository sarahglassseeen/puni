//! Chat channels (Telegram, Discord, Slack, …).
//!
//! Core owns the parts every channel shares; each platform is a driver in
//! the `punibot-channels` crate, registered at startup with
//! [`register_driver`]:
//!
//! - [`Channel`] / [`ChannelFactory`]: the driver interface.
//! - [`ChannelContext`]: what a driver gets: its config section, an HTTP
//!   client (proxied when `useProxy`), status reporting, and
//!   [`ChannelContext::receive`] for incoming messages.
//! - [`ChannelManager`]: starts and stops drivers from the config, tracks
//!   their real status, sends with retry.
//! - Inbound policy (`allowFrom`, pairing replies in DMs, channel commands)
//!   and the relay that turns agent events into channel messages
//!   (streaming by editing, progress text, tool hints), in `relay.rs`.

pub mod login;
pub mod relay;
pub mod settings;
pub mod text;

pub use async_trait::async_trait;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::watch;

use crate::config::Config;
use crate::state::AppState;

pub use login::{Login, LoginStep};
pub use settings::{all_channel_manifests, ChannelFieldManifest, ChannelManifest};

// ---------------------------------------------------------------------------
// Messages

/// Where a reply goes: the platform chat id plus driver data (thread, the
/// message to reply to, …). Stored per session so replies sent later (cron,
/// `message` tool) land in the same place.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub chat_id: String,
    #[serde(default)]
    pub meta: Value,
}

impl Target {
    pub fn new(chat_id: impl Into<String>) -> Self {
        Self { chat_id: chat_id.into(), meta: Value::Null }
    }
    /// A string field of `meta`.
    pub fn meta_str(&self, key: &str) -> Option<&str> {
        self.meta.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
    }
}

/// What an outgoing message is, so drivers can style it (tool hints in
/// italics, no reply-to for progress, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutKind {
    /// The agent's answer (also errors shown to the user).
    Answer,
    /// Text the model wrote before calling tools.
    Progress,
    /// One line per tool call, e.g. `read_file("notes.md")`.
    ToolHint,
    /// The pairing code sent to an unknown sender in a DM.
    Pairing,
    /// The reply to a channel command (`/stop`, `/new`, …).
    Command,
}

#[derive(Debug, Clone)]
pub struct Outbound {
    pub target: Target,
    pub text: String,
    pub kind: OutKind,
    /// Local files to attach.
    pub media: Vec<PathBuf>,
    /// Button rows (labels). Drivers without buttons show them as text.
    pub buttons: Vec<Vec<String>>,
    /// Sent on our own initiative (`message` tool, cron, heartbeat), not
    /// as a reply to something the user just wrote.
    pub proactive: bool,
    /// Ordered with the `message` tool, or for the owner himself. Answers and
    /// notices to others are not: a channel that is only to be read (e-mail
    /// without replies) keeps them.
    pub ordered: bool,
}

impl Outbound {
    pub fn text(target: Target, text: impl Into<String>, kind: OutKind) -> Self {
        Self { target, text: text.into(), kind, media: Vec::new(), buttons: Vec::new(), proactive: false, ordered: false }
    }
}

#[derive(Debug, Clone)]
pub struct SendError {
    pub message: String,
    /// Network errors, 5xx and rate limits: the manager retries these.
    pub retryable: bool,
    /// Wait this long before retrying (rate limits).
    pub retry_after: Option<Duration>,
}

/// How the error of a message begins that has gone out, but for files of it.
const WITHOUT: &str = "The message went out, but without ";

impl SendError {
    pub fn retry(message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: true, retry_after: None }
    }
    pub fn fatal(message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: false, retry_after: None }
    }
    /// Classify an HTTP status: 429 and 5xx are retryable.
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: status == 429 || status >= 500, retry_after: None }
    }
    /// Files that could not go along: which, and why, in words the model can
    /// pass on. `went`: everything else is there by now. Never tried again as a
    /// whole: the words would come a second time for the sake of a file.
    pub fn without_files(files: &[(&Path, String)], went: bool) -> Self {
        let list: Vec<String> = files.iter().map(|(p, why)| format!("{} ({why})", p.file_name().unwrap_or(p.as_os_str()).to_string_lossy())).collect();
        Self::fatal(format!("{}{}", if went { WITHOUT } else { "Nothing was sent: " }, list.join(", ")))
    }
    /// The message is there all the same, only without some of its files.
    pub fn went_out(&self) -> bool {
        self.message.starts_with(WITHOUT)
    }
    /// Its beginning is there already: sent again as a whole it would come twice.
    pub fn begun(&self) -> bool {
        let begins = ["Only the beginning of this message has arrived", "Only the beginning of this message went out", "Mới tới phần đầu của tin này", "Mới gửi đi phần đầu của tin này"];
        begins.iter().any(|b| self.message.starts_with(b))
    }
    /// It went out, but of a part of its words, or of all, nobody knows whether it
    /// has arrived: that it was not sent would be wrong as well.
    pub fn may_be_there(&self) -> bool {
        // (The drivers' `util::Parts` for one of several pieces, `util::unknown` for
        // the only one. In front of that stands a name and nothing else: where a file
        // may be there, more does, and the words are another matter.)
        let some = ["This message went out, but it is not known", "Tin này đã gửi đi, nhưng chưa biết"];
        let all = [" has got it, but never answered", " đã nhận nhưng không trả lời"];
        some.iter().any(|b| self.message.starts_with(b)) || all.iter().any(|b| self.message.split_once(b).is_some_and(|(who, _)| !who.contains([':', '('])))
    }
}

/// Why a file is not sent: it has more than the `most` bytes `place` takes.
pub fn too_large(most: u64, place: &str) -> String {
    let (n, unit) = if most < 1024 * 1024 { (most / 1024, "KB") } else { (most / 1024 / 1024, "MB") };
    format!("larger than {n} {unit}, the most {place} takes")
}

impl From<reqwest::Error> for SendError {
    fn from(e: reqwest::Error) -> Self {
        // Without the address: a token may stand in it, and this text is told
        // to the model.
        SendError::retry(e.without_url().to_string())
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A message received from a platform, handed to [`ChannelContext::receive`].
#[derive(Debug, Clone, Default)]
pub struct Inbound {
    /// The platform user who wrote it (checked against `allowFrom` and
    /// pairing unless `authorization_id` is set).
    pub sender_id: String,
    /// Display name, if known. In a group the model reads it in front of the
    /// message, else the id.
    pub sender_name: Option<String>,
    /// Where to reply.
    pub chat_id: String,
    pub text: String,
    /// Downloaded attachments. Audio is transcribed before the turn.
    pub media: Vec<PathBuf>,
    /// Direct message: unknown senders get a pairing code. In groups they
    /// are ignored silently.
    pub is_dm: bool,
    /// Check this id instead of the sender (a group or room allowed as a
    /// whole). In a direct chat it is the entry of `allowFrom` that names the
    /// sender himself where that is not his id (a username, his number written
    /// another way): `/pairing` is only for people let in by such an entry or
    /// by pairing. A driver that sets `authorized` may give it as well.
    pub authorization_id: Option<String>,
    /// Defaults to `<channel>:<chat_id>`; drivers that keep threads apart
    /// pass their own (e.g. `slack:C1:1712.33`).
    pub session_key: Option<String>,
    /// Kept in the reply [`Target`] (thread id, message to reply to, …).
    pub meta: Value,
    /// The driver already decided: `Some(true)` skips the `allowFrom` /
    /// pairing check (its own DM or room policy allowed the sender),
    /// `Some(false)` refuses (pairing reply in DMs). `None`: core checks.
    pub authorized: Option<bool>,
}

/// Fires when the manager stops a channel.
#[derive(Clone)]
pub struct Stop(watch::Receiver<bool>);

impl Stop {
    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }
    /// Resolves once the channel is being stopped.
    pub async fn wait(&mut self) {
        while !*self.0.borrow() {
            if self.0.changed().await.is_err() {
                return;
            }
        }
    }
    /// Sleep, but wake early when stopped. Returns `false` when stopped.
    pub async fn sleep(&mut self, d: Duration) -> bool {
        tokio::select! {
            _ = tokio::time::sleep(d) => !self.is_set(),
            _ = self.wait() => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Driver interface

#[async_trait]
pub trait Channel: Send + Sync + 'static {
    /// Connect and handle messages until `stop` fires. Reconnect on network
    /// errors internally (calling [`ChannelContext::set_reconnecting`]);
    /// return `Err` only for errors a retry cannot fix (bad token, missing
    /// permission): the channel is then shown as failed.
    async fn run(self: Arc<Self>, stop: Stop) -> Result<(), String>;

    /// Deliver one message. Long text must be split by the driver. A file that
    /// could not go along is an error ([`SendError::without_files`]): whoever
    /// sent it would else be told that it is there.
    async fn send(&self, msg: &Outbound) -> Result<(), SendError>;

    /// The chat in which the answer to a message for `to` comes. A name or the id
    /// of a person may lead to one with an id of its own. `None`: into none that
    /// is there yet (each thread of a channel is one of its own), or it cannot be
    /// told. `buttons`: the message has some, and a click comes back from the
    /// place they stand in.
    async fn chat_of(&self, to: &str, _buttons: bool) -> Option<String> {
        Some(to.to_string())
    }

    /// Whether answers are streamed by editing a message (`streaming` config).
    fn streaming(&self) -> bool {
        false
    }

    /// Minimum time between two [`Channel::stream_update`] calls for one stream.
    fn stream_interval(&self) -> Duration {
        Duration::from_millis(1000)
    }

    /// Show the text streamed so far (`text` is the whole text, not a
    /// delta). The first call posts a message, later calls edit it; with
    /// `done` the text is final (format it, split what does not fit).
    async fn stream_update(&self, _target: &Target, _stream_id: &str, _text: &str, _done: bool) -> Result<(), SendError> {
        Ok(())
    }

    /// The model call is being retried: drop what was shown for this stream.
    async fn stream_discard(&self, _target: &Target, _stream_id: &str) {}

    /// A turn started for this chat (typing indicator, "👀" reaction, …). `target`
    /// is the message that began it, here and at its end, whatever came between.
    async fn turn_started(&self, _target: &Target) {}

    /// The turn finished (remove the reaction, add a "done" one, …).
    async fn turn_finished(&self, _target: &Target) {}
}

#[async_trait]
pub trait ChannelFactory: Send + Sync + 'static {
    /// Config key under `channels` (`telegram`, `discord`, …).
    fn name(&self) -> &'static str;
    /// Build the driver. Errors here are config errors (shown as failed).
    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String>;
    /// Check the credentials against the platform (Settings → Check).
    /// Returns a short description such as "bot @punibot".
    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String>;

    /// The owner has switched the channel off (also called at every start while
    /// it is off). A driver that keeps where it stopped reading forgets it here:
    /// what comes until the channel is on again is not for PUNI. Not called when
    /// only PUNI is closed.
    fn switched_off(&self) {}

    /// Whether [`ChannelFactory::login`] is implemented (Settings then shows
    /// a sign-in button).
    fn supports_login(&self) -> bool {
        false
    }

    /// Interactive sign-in (QR scan, OAuth, …), reporting each step through
    /// `login`. Returns settings to merge into `channels.<name>` (dotted
    /// keys allowed); credentials may also be kept in the driver's own files
    /// under `config::data_dir()`.
    async fn login(&self, _ctx: &ChannelContext, _login: Login) -> Result<Map<String, Value>, String> {
        Err("This channel has no interactive sign-in.".into())
    }
}

static DRIVERS: OnceLock<RwLock<HashMap<&'static str, Arc<dyn ChannelFactory>>>> = OnceLock::new();

fn drivers() -> &'static RwLock<HashMap<&'static str, Arc<dyn ChannelFactory>>> {
    DRIVERS.get_or_init(Default::default)
}

/// Make a driver available. Call before the runtime starts.
pub fn register_driver(f: Arc<dyn ChannelFactory>) {
    drivers().write().unwrap().insert(f.name(), f);
}

pub fn driver(name: &str) -> Option<Arc<dyn ChannelFactory>> {
    drivers().read().unwrap().get(name).cloned()
}

/// Names of the channels this build can run.
pub fn supported_channels() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = drivers().read().unwrap().keys().copied().collect();
    v.sort();
    v
}

// ---------------------------------------------------------------------------
// Status

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    Stopped,
    /// Connecting, or reconnecting after an error (see `error`).
    Starting,
    Running,
    Failed,
    /// Enabled in config but this build has no driver for it.
    Unsupported,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelStatus {
    pub state: ChannelState,
    pub error: Option<String>,
    /// Who we are connected as ("bot @x"), once running.
    pub detail: Option<String>,
}

impl Default for ChannelStatus {
    fn default() -> Self {
        Self { state: ChannelState::Stopped, error: None, detail: None }
    }
}

type StatusCell = Arc<Mutex<ChannelStatus>>;

// ---------------------------------------------------------------------------
// Context

/// Everything a driver gets from the core.
#[derive(Clone)]
pub struct ChannelContext {
    pub name: String,
    /// `channels.<name>` from the config.
    pub section: Map<String, Value>,
    /// Shared client; proxied when the section has `useProxy: true`.
    pub http: reqwest::Client,
    pub state: Arc<AppState>,
    status: StatusCell,
    proxy: Option<String>,
}

/// Look up `a.b.c` (dotted keys address nested objects; a literal key with
/// dots is tried first).
fn lookup<'a>(section: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if let Some(v) = section.get(key) {
        return Some(v);
    }
    let mut parts = key.split('.');
    let mut cur = section.get(parts.next()?)?;
    for p in parts {
        cur = cur.get(p)?;
    }
    Some(cur)
}

/// See [`ChannelContext::list`].
fn list_in(section: &Map<String, Value>, key: &str) -> Vec<String> {
    match lookup(section, key) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s.split([',', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

impl ChannelContext {
    pub fn new(state: Arc<AppState>, name: &str, section: Map<String, Value>, cfg: &Config) -> Self {
        let proxy = if section.get("useProxy").and_then(Value::as_bool) == Some(true) { crate::config::network_proxy(cfg) } else { None };
        let http = crate::providers::client_for(&state.http, proxy.as_deref()).unwrap_or_else(|_| state.http.clone());
        Self { name: name.to_string(), section, http, state, status: Arc::new(Mutex::new(ChannelStatus::default())), proxy }
    }

    pub fn value(&self, key: &str) -> Option<&Value> {
        lookup(&self.section, key)
    }

    /// A trimmed string setting ("" when missing). `${VAR}` is expanded.
    pub fn str(&self, key: &str) -> String {
        match self.value(key) {
            Some(Value::String(s)) => crate::config::expand_env(s.trim()),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    }

    /// A string setting exactly as written (no trimming): prefixes such as
    /// "Re: ", passwords.
    pub fn str_raw(&self, key: &str) -> String {
        match self.value(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    }

    /// The network proxy when this channel has `useProxy: true` (for
    /// WebSocket connections; `http` already uses it).
    pub fn proxy_url(&self) -> Option<String> {
        self.proxy.clone()
    }

    pub fn str_or(&self, key: &str, default: &str) -> String {
        let s = self.str(key);
        if s.is_empty() { default.to_string() } else { s }
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        match self.value(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
            _ => default,
        }
    }

    pub fn int(&self, key: &str, default: i64) -> i64 {
        match self.value(key) {
            Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(default),
            Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
            _ => default,
        }
    }

    pub fn float(&self, key: &str, default: f64) -> f64 {
        match self.value(key) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
            Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
            _ => default,
        }
    }

    /// A list setting: JSON array, or a comma/newline separated string.
    pub fn list(&self, key: &str) -> Vec<String> {
        list_in(&self.section, key)
    }

    /// `allowFrom`: `*` allows everyone; ids match exactly. Senders approved
    /// through pairing are allowed too.
    pub fn is_allowed(&self, id: &str) -> bool {
        let allow = self.list("allowFrom");
        allow.iter().any(|a| a == "*" || a == id) || crate::pairing::is_approved(&self.name, id)
    }

    /// Where downloaded attachments go: `<data>/media/<channel>/`.
    pub fn media_dir(&self) -> PathBuf {
        let dir = crate::config::media_dir().join(&self.name);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// Connected and receiving. `detail` says as whom ("bot @x").
    pub fn set_connected(&self, detail: Option<String>) {
        let mut s = self.status.lock().unwrap();
        s.state = ChannelState::Running;
        s.error = None;
        if detail.is_some() {
            s.detail = detail;
        }
    }

    /// Lost the connection; the driver is retrying.
    pub fn set_reconnecting(&self, error: &str) {
        let mut s = self.status.lock().unwrap();
        s.state = ChannelState::Starting;
        s.error = Some(error.to_string());
    }

    pub fn status(&self) -> ChannelStatus {
        self.status.lock().unwrap().clone()
    }

    /// Hand an incoming message to the agent: checks `allowFrom` and
    /// pairing, handles channel commands, transcribes audio, then starts
    /// (or joins) a turn whose output the relay sends back. Returns whether
    /// the message was accepted.
    pub async fn receive(&self, channel: Arc<dyn Channel>, msg: Inbound) -> bool {
        relay::receive(self, channel, msg).await
    }
}

// ---------------------------------------------------------------------------
// Manager

struct Running {
    channel: Arc<dyn Channel>,
    ctx: ChannelContext,
    stop: watch::Sender<bool>,
    sig: String,
}

#[derive(Default)]
pub struct ChannelManager {
    running: tokio::sync::RwLock<HashMap<String, Running>>,
    /// Status of channels that are not running (stopped, failed, unsupported).
    idle: Mutex<HashMap<String, ChannelStatus>>,
    /// By channel: held while it is brought in line with the config.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) relays: relay::Relays,
    logins: login::Logins,
}

fn section_of(cfg: &Config, name: &str) -> Option<Map<String, Value>> {
    cfg.channels.get(name).and_then(Value::as_object).cloned()
}

fn is_enabled(section: Option<&Map<String, Value>>) -> bool {
    section.and_then(|s| s.get("enabled")).and_then(Value::as_bool).unwrap_or(false)
}

/// A per-channel switch: the channel's own setting, else the channel's
/// manifest default (WeChat and WhatsApp keep progress off, as nanobot
/// does), else `channels.<key>`, else `default`.
pub fn channel_flag(cfg: &Config, name: &str, key: &str, default: bool) -> bool {
    if let Some(v) = cfg.channels.get(name).and_then(|s| s.get(key)).and_then(Value::as_bool) {
        return v;
    }
    let manifest_default = settings::manifest(name)
        .and_then(|m| m.fields.into_iter().find(|f| f.field == key))
        .map(|f| f.default_text())
        .filter(|t| !t.is_empty());
    if let Some(t) = manifest_default {
        return t == "true";
    }
    cfg.channels.get(key).and_then(Value::as_bool).unwrap_or(default)
}

impl ChannelManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start, restart or stop every channel to match the config. Channels
    /// whose settings did not change keep running.
    pub async fn sync_all(&self, state: &Arc<AppState>, cfg: &Config) {
        let mut names: Vec<String> = cfg.channels.iter().filter(|(_, v)| v.is_object()).map(|(k, _)| k.clone()).collect();
        for k in self.running.read().await.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
        for name in names {
            if name == "websocket" {
                continue;
            }
            self.sync_channel(state, cfg, &name).await;
        }
    }

    /// Bring one channel in line with the config.
    pub async fn sync_channel(&self, state: &Arc<AppState>, cfg: &Config, name: &str) {
        // One after the other: of two saves in a row the later one has to stand.
        let turn = self.turns.lock().unwrap().entry(name.to_string()).or_default().clone();
        let _turn = turn.lock().await;
        let section = section_of(cfg, name);
        let enabled = is_enabled(section.as_ref());
        // (One without the proxy goes on when that is another.)
        let proxied = section.as_ref().and_then(|s| s.get("useProxy")).and_then(Value::as_bool) == Some(true);
        let sig = section.as_ref().map(|s| Value::Object(s.clone()).to_string()).unwrap_or_default()
            + &crate::config::network_proxy(cfg).filter(|_| proxied).unwrap_or_default();
        {
            let running = self.running.read().await;
            if let Some(r) = running.get(name) {
                if enabled && r.sig == sig && r.ctx.status().state != ChannelState::Failed {
                    return;
                }
            }
        }
        if let Some(stop) = self.stop_channel(name).await {
            let now = if enabled { ChannelState::Starting } else { ChannelState::Stopped };
            self.idle.lock().unwrap().insert(name.to_string(), ChannelStatus { state: now, ..Default::default() });
            // The driver may still be writing down how far it has read, and the next
            // one needs its port. (A listener in a task of its own holds a `Stop` too.)
            let _ = tokio::time::timeout(Duration::from_secs(5), stop.closed()).await;
        }
        if !enabled {
            self.idle.lock().unwrap().insert(name.to_string(), ChannelStatus::default());
            if let Some(factory) = driver(name) {
                factory.switched_off();
            }
            return;
        }
        let Some(factory) = driver(name) else {
            self.idle.lock().unwrap().insert(
                name.to_string(),
                ChannelStatus { state: ChannelState::Unsupported, error: Some(format!("punibot cannot run the '{name}' channel yet")), detail: None },
            );
            return;
        };
        let ctx = ChannelContext::new(state.clone(), name, section.unwrap_or_default(), cfg);
        let channel = match factory.create(ctx.clone()) {
            Ok(c) => c,
            Err(e) => {
                self.idle.lock().unwrap().insert(name.to_string(), ChannelStatus { state: ChannelState::Failed, error: Some(e), detail: None });
                return;
            }
        };
        {
            let mut s = ctx.status.lock().unwrap();
            s.state = ChannelState::Starting;
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        self.idle.lock().unwrap().remove(name);
        self.running.write().await.insert(name.to_string(), Running { channel: channel.clone(), ctx: ctx.clone(), stop: stop_tx, sig });
        let status = ctx.status.clone();
        let stop = Stop(stop_rx);
        let st = state.clone();
        tokio::spawn(async move {
            let stopped = stop.clone();
            let result = channel.run(stop).await;
            {
                let mut s = status.lock().unwrap();
                match result {
                    _ if stopped.is_set() => *s = ChannelStatus::default(),
                    Ok(()) => {
                        s.state = ChannelState::Failed;
                        s.error = Some("The channel stopped unexpectedly.".into());
                    }
                    Err(e) => {
                        s.state = ChannelState::Failed;
                        s.error = Some(e);
                    }
                }
            }
            st.broadcast_all(&json!({ "event": "channels_changed" })).await;
        });
    }

    /// Tells a running driver to stop. What it returns is `closed()` once the
    /// driver has ended, with every task of it that waits for the same `Stop`.
    async fn stop_channel(&self, name: &str) -> Option<watch::Sender<bool>> {
        let stop = self.running.write().await.remove(name)?.stop;
        let _ = stop.send(true);
        Some(stop)
    }

    pub async fn stop_all(&self) {
        let names: Vec<String> = self.running.read().await.keys().cloned().collect();
        for n in names {
            self.stop_channel(&n).await;
        }
    }

    pub async fn status(&self, name: &str) -> ChannelStatus {
        if let Some(r) = self.running.read().await.get(name) {
            return r.ctx.status();
        }
        self.idle.lock().unwrap().get(name).cloned().unwrap_or_default()
    }

    /// Status without waiting (for the UI thread); `None` while busy.
    pub fn try_status(&self, name: &str) -> Option<ChannelStatus> {
        let running = self.running.try_read().ok()?;
        if let Some(r) = running.get(name) {
            return Some(r.ctx.status());
        }
        Some(self.idle.lock().unwrap().get(name).cloned().unwrap_or_default())
    }

    /// The running driver. While it is being started anew this waits for the next
    /// one: an answer that is ready just then would else be lost.
    pub async fn get(&self, name: &str) -> Option<(Arc<dyn Channel>, ChannelContext)> {
        if let Some(found) = self.running_now(name).await {
            return Some(found);
        }
        let turn = self.turns.lock().unwrap().get(name).cloned()?;
        let _turn = turn.lock().await;
        self.running_now(name).await
    }

    async fn running_now(&self, name: &str) -> Option<(Arc<dyn Channel>, ChannelContext)> {
        self.running.read().await.get(name).map(|r| (r.channel.clone(), r.ctx.clone()))
    }
}

/// Send with the configured retry policy (`channels.sendMaxRetries`,
/// default 3 attempts; waits 1, 2, 4 s with jitter, or what the platform
/// asked for).
pub async fn send_with_retry(cfg: &Config, channel: &dyn Channel, msg: &Outbound) -> Result<(), SendError> {
    let max = cfg.channels.get("sendMaxRetries").and_then(Value::as_u64).unwrap_or(3).clamp(1, 10) as u32;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match channel.send(msg).await {
            Ok(()) => return Ok(()),
            Err(e) if !e.retryable || attempt >= max => return Err(e),
            Err(e) => {
                let base = [1.0f64, 2.0, 4.0][((attempt - 1) as usize).min(2)];
                let jitter = base / 2.0 + (base / 2.0) * (rand_unit());
                let wait = e.retry_after.unwrap_or(Duration::from_secs_f64(jitter)).min(Duration::from_secs(60));
                tokio::time::sleep(wait).await;
            }
        }
    }
}

fn rand_unit() -> f64 {
    let mut b = [0u8; 4];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    u32::from_le_bytes(b) as f64 / u32::MAX as f64
}

/// A message as a local chat shows it: files as `[Attached file: …]` lines,
/// which the app draws as cards.
pub fn local_message(text: &str, media: &[PathBuf], buttons: &[Vec<String>]) -> Value {
    let mut body = text.to_string();
    for p in media {
        body.push_str(&format!("\n[Attached file: {}]", p.display()));
    }
    if !buttons.is_empty() {
        body.push('\n');
        for row in buttons {
            body.push('\n');
            body.push_str(&row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" "));
        }
    }
    json!({ "event": "message", "role": "assistant", "text": body, "created_at_ms": chrono::Utc::now().timestamp_millis() })
}

/// Which session a chat belongs to, and the way to it. What stands behind the
/// channel in the key of a session is its chat (`100:thread:555`,
/// `<workspace>:<session>`): the target stored there is its own, whatever the
/// platform calls it. Else `chat_id` is an id of the platform, and the session
/// whose key says more than that id is found by it (thread 555). Every other id
/// is another chat, which gets nothing of a way that is not its own: `None`.
fn addressed(state: &AppState, channel: &str, chat_id: &str) -> Option<(String, Target)> {
    // (While PUNI answers there, the way of its answer: a file that goes with it
    // belongs into the same mail thread, also when another mail has come since.)
    let way = |key: &str| stored_target(state, key).map(|t| relay::answering(state, channel, key).unwrap_or(t));
    let key = key_of(channel, chat_id);
    if let Some(target) = way(&key) {
        return Some((key, target));
    }
    let longer = state.db.lock().unwrap().session_of_chat(channel, chat_id)?;
    way(&longer).map(|t| (longer, t))
}

fn key_of(channel: &str, chat_id: &str) -> String {
    // (Addresses are compared in lower case, and stored so.)
    format!("{channel}:{}", if channel == "email" { chat_id.to_lowercase() } else { chat_id.to_string() })
}

/// Send a message to a chat on a channel (cron and heartbeat results). Uses
/// the stored reply target of the session `<channel>:<chat_id>` when there is
/// one, so threads are kept.
pub async fn send_outbound(
    state: &AppState,
    channel: &str,
    chat_id: &str,
    text: &str,
    media: &[PathBuf],
    buttons: &[Vec<String>],
) -> Result<String, String> {
    // (A report to the owner himself is as good as ordered.)
    let cfg = state.config.read().await.clone();
    let own = matches!(company(state, &cfg, &key_of(&channel.trim().to_lowercase(), chat_id.trim())), Company::Owner);
    let (key, sent) = bring(state, channel, chat_id, text, media, buttons, own).await;
    sent.map_err(|e| e.message)?;
    Ok(if key.starts_with(crate::events::LOCAL_SESSION_PREFIX) { "Sent to the chat".into() } else { format!("Sent to {}:{chat_id}", channel.trim().to_lowercase()) })
}

/// The same for the `message` tool, and the session the message belongs to: that
/// in which its answer comes (`""`: in none that is there yet).
pub(crate) async fn deliver(
    state: &AppState,
    channel: &str,
    chat_id: &str,
    text: &str,
    media: &[PathBuf],
    buttons: &[Vec<String>],
) -> (String, Result<(), SendError>) {
    bring(state, channel, chat_id, text, media, buttons, true).await
}

async fn bring(
    state: &AppState,
    channel: &str,
    chat_id: &str,
    text: &str,
    media: &[PathBuf],
    buttons: &[Vec<String>],
    ordered: bool,
) -> (String, Result<(), SendError>) {
    let (ch, chat_id) = (channel.trim().to_lowercase(), chat_id.trim());
    if ch == "websocket" || ch == "webui" {
        state.send_to_chat(chat_id, &local_message(text, media, buttons)).await;
        return (crate::events::local_session_key(chat_id), Ok(()));
    }
    let found = addressed(state, &ch, chat_id);
    let Some((driver, _)) = state.channels.get(&ch).await else {
        return (found.map_or_else(|| key_of(&ch, chat_id), |(key, _)| key), Err(SendError::fatal(format!("Channel '{ch}' is not running"))));
    };
    let (key, target) = match found {
        Some(known) => known,
        None => match driver.chat_of(chat_id, !buttons.is_empty()).await {
            Some(chat) => addressed(state, &ch, &chat).unwrap_or_else(|| (key_of(&ch, &chat), Target::new(chat))),
            None => (String::new(), Target::new(chat_id)),
        },
    };
    let msg = Outbound { target, text: text.to_string(), kind: OutKind::Answer, media: media.to_vec(), buttons: buttons.to_vec(), proactive: true, ordered };
    let cfg = state.config.read().await.clone();
    let sent = send_with_retry(&cfg, driver.as_ref(), &msg).await;
    (key, sent)
}

/// Writes into the history of a chat what PUNI has said there outside its
/// turns, once that has gone out: the next turn there has to know what an answer
/// is about. Nothing but the words that were sent, not why or for whom: somebody
/// else may read that chat.
pub(crate) async fn keep_said(state: &AppState, session_key: &str, text: &str) {
    // (No chat for it, or a name only the platform knows, `@news`: none is stored
    // under that.)
    if session_key.split_once(':').is_none_or(|(_, id)| id.starts_with(['#', '@', '<'])) {
        return;
    }
    let scope = state.resolve_session_scope(session_key, session_key).await;
    let now = chrono::Utc::now().timestamp_millis();
    let preview: String = text.chars().take(120).collect();
    let said = crate::db::StoredMessage { role: "assistant".into(), content: text.to_string(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: now, unseen: None };
    {
        let db = state.db.lock().unwrap();
        let _ = db.ensure_session(session_key, Some(&scope), None);
        let _ = db.append_message(session_key, &said);
        let _ = db.set_title_and_preview(session_key, None, Some(&preview), now);
    }
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

/// A message that did not reach its chat, or of which nobody knows whether it did,
/// is shown on this PC as well, with the reason as far as it is known: nobody would
/// know that there was one.
pub(crate) async fn not_delivered(state: &AppState, session_key: &str, text: &str, why: &str) {
    let channel = session_key.split(':').next().unwrap_or_default();
    let preview: String = text.chars().take(120).collect();
    let _ = state.db.lock().unwrap().set_title_and_preview(session_key, None, Some(&preview), chrono::Utc::now().timestamp_millis());
    // (Told that it was not sent, the owner would send all of it again.)
    let unsure = SendError::fatal(why).may_be_there();
    let why: String = why.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    let why = if why.is_empty() { why } else { format!(" ({why})") };
    let text = if unsure {
        say!("It is not certain that all of this has arrived in {channel}{why}: {text}", "Chưa chắc tin này đã tới {channel} trọn vẹn{why}: {text}")
    } else {
        say!("This could not be sent to {channel}{why}: {text}", "Chưa gửi được tin này tới {channel}{why}: {text}")
    };
    state.broadcast_all(&json!({ "event": "notification", "session_key": session_key, "text": text })).await;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

/// The reply target remembered for a channel session.
pub fn stored_target(state: &AppState, session_key: &str) -> Option<Target> {
    let meta = state.db.lock().unwrap().get_metadata(session_key);
    serde_json::from_value(meta.get("channel_target")?.clone()).ok()
}

/// Channels whose drivers call a chat direct, so that a stranger gets his code
/// there, although others read along: a Linear session stands under an issue.
const READ_BY_OTHERS: &[&str] = &["linear"];

/// Every chat of this channel is a group, also one that was stored as a direct
/// one before this was known.
pub(crate) fn read_by_others(channel: &str) -> bool {
    READ_BY_OTHERS.contains(&channel)
}

/// Channels where a private chat becomes a group and keeps its id: others are
/// invited into the very same room. Their drivers look at each message whether it
/// is one by now.
const ROOMS_THAT_GROW: &[&str] = &["matrix", "mochat"];

/// Who is at the other end of a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Company {
    /// The owner: a chat of the app, or the private chat of a channel with the
    /// only person who is let in there.
    Owner,
    /// One person, who may be somebody else.
    Person,
    /// Several people.
    Group,
}

/// The people who are let in to a channel, by the entries that do it:
/// `allowFrom`, and who was approved by pairing.
fn let_in(cfg: &Config, channel: &str) -> Vec<String> {
    let section = cfg.channels.get(channel).and_then(Value::as_object);
    let listed = section.into_iter().flat_map(|s| ["allowFrom", "dm.allowFrom"].into_iter().flat_map(move |k| list_in(s, k)));
    // (Groups may stand in the same list: Telegram's begin like this, WeChat's end so.)
    let people = listed.filter(|id| !id.starts_with('-') && !id.ends_with("@chatroom"));
    people.chain(crate::pairing::approved_list().into_iter().filter(|(c, _)| c == channel).map(|(_, id)| id)).collect()
}

/// Whose chat this is, as far as PUNI can be sure of it. Not to be called while
/// the database is locked.
pub fn company(state: &AppState, cfg: &Config, session_key: &str) -> Company {
    let Some((channel, _)) = session_key.split_once(':').filter(|_| !crate::rules::in_app(session_key)) else { return Company::Owner };
    let meta = state.db.lock().unwrap().get_metadata(session_key);
    if meta["channel_group"] == true || read_by_others(channel) {
        return Company::Group;
    }
    // (`cli:direct` in a journal nanobot began, a helper's `sub:…`.)
    if meta["channel"] != channel && !cfg.channels.get(channel).is_some_and(Value::is_object) {
        return Company::Owner;
    }
    // In many private chats the chat has the id of the person: that tells for
    // those stored before `channel_person` was.
    let ids: Vec<&str> = std::iter::once(&meta["channel_target"]["chat_id"]).chain(meta["channel_person"].as_array().into_iter().flatten()).filter_map(Value::as_str).collect();
    let people = let_in(cfg, channel);
    let only = !people.is_empty() && people.iter().all(|p| p != "*" && ids.iter().any(|id| id.eq_ignore_ascii_case(p)));
    if only && meta["channel_group"] == false { Company::Owner } else { Company::Person }
}

/// `person`: the message came from a chat with one person, known by these ids. A
/// chat stays what it is, so one that is known to be direct is not made a group
/// by a driver that cannot tell (a button that was pressed), but where a room can
/// grow (`ROOMS_THAT_GROW`).
pub(crate) fn remember_target(state: &AppState, session_key: &str, channel: &str, target: &Target, scope: &crate::state::WorkspaceScope, person: Option<Vec<&str>>) {
    let db = state.db.lock().unwrap();
    let _ = db.ensure_session(session_key, Some(scope), None);
    let grows = ROOMS_THAT_GROW.contains(&channel);
    let _ = db.update_metadata(session_key, |m| {
        m.insert("channel".into(), json!(channel));
        m.insert("channel_target".into(), serde_json::to_value(target).unwrap_or(Value::Null));
        if person.is_some() || grows || read_by_others(channel) || !m.contains_key("channel_group") {
            m.insert("channel_group".into(), json!(person.is_none()));
        }
        if let Some(ids) = &person {
            m.insert("channel_person".into(), json!(ids));
        }
    });
    // The same people read the threads of the room, and the room around a thread.
    if grows && person.is_none() {
        for key in db.group_chats(session_key).unwrap_or_default() {
            if db.get_metadata(&key)["channel_group"] != true {
                let _ = db.update_metadata(&key, |m| drop(m.insert("channel_group".into(), json!(true))));
            }
        }
    }
}

/// The pairing message sent to unknown senders in a DM. It names no command:
/// strangers would only try it themselves.
pub fn pairing_reply(code: &str) -> String {
    say!(
        "Hi! This is PUNI, a private assistant that has not met you yet.\n\nYour pairing code is: `{code}`\n\nPlease pass it on to PUNI's owner, who approves it in the PUNI app. Then just write again.",
        "Chào bạn! Mình là PUNI, một trợ lý riêng, và chưa biết bạn là ai.\n\nMã ghép đôi (pairing code) của bạn: `{code}`\n\nBạn gửi mã này cho chủ của PUNI nhé: họ duyệt mã trong app PUNI, xong bạn nhắn lại là được."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_without_its_file_says_so() {
        let (a, b) = (Path::new("C:/x/ảnh.jpg"), Path::new("C:/x/b.webp"));
        let files = [(a, too_large(5 * 1024 * 1024, "WhatsApp")), (b, too_large(500 * 1024, "WhatsApp"))];
        let went = SendError::without_files(&files, true);
        assert_eq!(went.message, "The message went out, but without ảnh.jpg (larger than 5 MB, the most WhatsApp takes), b.webp (larger than 500 KB, the most WhatsApp takes)");
        assert!(went.went_out() && !went.retryable, "the words must not come twice");
        let nothing = SendError::without_files(&files[..1], false);
        assert!(nothing.message.starts_with("Nothing was sent: ảnh.jpg (") && !nothing.went_out() && !nothing.retryable);
        assert!(!SendError::fatal("HTTP 403").went_out());
    }

    /// (The drivers' tests hold these words against what the drivers really say.)
    #[test]
    fn a_message_that_may_be_there_says_so() {
        for (said, may_be, begun) in [
            ("This message went out, but it is not known whether the part that ends with \"mai nhé\" arrived", true, false),
            ("Tin này đã gửi đi, nhưng chưa biết phần kết thúc bằng \"mai nhé\" có tới nơi không", true, false),
            ("signal-cli has got it, but never answered: it is not known whether it arrived", true, false),
            ("Máy chủ gửi thư đã nhận nhưng không trả lời: chưa biết có tới nơi không", true, false),
            ("Only the beginning of this message went out, up to \"mai nhé\": no net", false, true),
            ("Mới gửi đi phần đầu của tin này, đến chỗ \"mai nhé\": no net", false, true),
            ("Only the beginning of this message has arrived, up to \"mai nhé\": no net", false, true),
            // A file may be there, the words are not, or they are for certain.
            ("The words of this message were not sent: no net; without a.mp4 (NapCat has got it, but never answered: it is not known whether it arrived)", false, false),
            ("Phần chữ của tin này chưa được gửi: no net; thiếu a.mp4 (NapCat đã nhận nhưng không trả lời: chưa biết có tới nơi không)", false, false),
            ("The message went out, but without a.pdf (Telegram has got it, but never answered: it is not known whether it arrived)", false, false),
            ("cannot be reached", false, false),
            ("", false, false),
        ] {
            let e = SendError::fatal(said);
            assert_eq!((e.may_be_there(), e.begun()), (may_be, begun), "{said}");
        }
    }

    #[test]
    fn dotted_lookup() {
        let s: Map<String, Value> = serde_json::from_value(json!({ "dm": { "enabled": false, "allowFrom": ["a"] }, "x.y": 1 })).unwrap();
        assert_eq!(lookup(&s, "dm.enabled"), Some(&json!(false)));
        assert_eq!(lookup(&s, "x.y"), Some(&json!(1)));
        assert_eq!(lookup(&s, "dm.missing"), None);
    }
}
