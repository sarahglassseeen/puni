//! Mochat (Tailchat-based "claw" API), ported from nanobot's
//! `channels/mochat`: a Socket.IO connection (msgpack parser unless
//! `socketDisableMsgpack`) authenticated with the claw token, subscribing to
//! sessions (direct chats) and panels (group channels); while the socket is
//! down, HTTP workers long-poll sessions (`/api/claw/sessions/watch`) and
//! poll panels. Session cursors are kept in `<data>/mochat/session_cursors.json`.
//!
//! Config (`channels.mochat`): `clawToken`, `baseUrl`, `agentUserId`,
//! `sessions`/`panels` (ids, `*` discovers them), `allowFrom`, `socketUrl`,
//! `socketPath`, `socketDisableMsgpack`, `socketReconnectDelayMs`,
//! `socketMaxReconnectDelayMs`, `socketConnectTimeoutMs`,
//! `refreshIntervalMs`, `watchTimeoutMs`, `watchLimit`, `retryDelayMs`,
//! `maxRetryAttempts`, `mention.requireInGroups`, `groups`
//! (`{"<group or panel id or *>": {"requireMention": bool}}`),
//! `replyDelayMode` (`non-mention`: panel messages without a mention are
//! collected and answered together after `replyDelayMs`, a mention answers
//! at once; `off`), `useProxy`.

pub mod msgpack;
pub mod socketio;
use crate::ws;

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, Outbound, SendError, Stop};
use serde_json::{json, Map, Value};
use socketio::Packet;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::Message;

const MAX_SEEN_IDS: usize = 2000;
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const REJECTED: &str = "Mochat rejected the claw token: check clawToken.";

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "mochat"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let s = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(Mochat::new(ctx, s)))
    }

    /// Without a place to read on from every session begins at its end again
    /// (`cold_sessions`): what is written while the channel is off is not for PUNI.
    fn switched_off(&self) {
        match std::fs::remove_file(cursor_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!("mochat: cannot forget the cursors: {e}"),
            _ => {}
        }
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let s = Settings::from_ctx(ctx)?;
        match post_json(&ctx.http, &s, "/api/claw/sessions/list", json!({}), Duration::from_secs(15)).await {
            Ok(v) => Ok(format!("Mochat: {} sessions", v.get("sessions").and_then(Value::as_array).map(Vec::len).unwrap_or(0))),
            Err(e) if e.rejected() => Err(REJECTED.into()),
            Err(e) => Err(format!("Could not check the claw token: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Settings and pure helpers

struct Settings {
    base_url: String,
    socket_url: String,
    socket_path: String,
    msgpack: bool,
    reconnect_delay: u64,
    reconnect_max: u64,
    connect_timeout: u64,
    refresh_interval: u64,
    watch_timeout: u64,
    watch_limit: i64,
    retry_delay: u64,
    max_attempts: u32,
    token: String,
    agent_user_id: String,
    sessions: Vec<String>,
    panels: Vec<String>,
    require_in_groups: bool,
    groups: Map<String, Value>,
    delay_non_mention: bool,
    reply_delay: u64,
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let token = ctx.str("clawToken");
        if token.is_empty() {
            return Err("Mochat clawToken is missing.".into());
        }
        let ms = |k: &str, d: i64| ctx.int(k, d).max(0) as u64;
        Ok(Self {
            base_url: ctx.str_or("baseUrl", "https://mochat.io").trim_end_matches('/').to_string(),
            socket_url: ctx.str("socketUrl"),
            socket_path: ctx.str_or("socketPath", "/socket.io"),
            msgpack: !ctx.bool("socketDisableMsgpack", false),
            reconnect_delay: ms("socketReconnectDelayMs", 1000).max(100),
            reconnect_max: ms("socketMaxReconnectDelayMs", 10000).max(100),
            connect_timeout: ms("socketConnectTimeoutMs", 10000).max(1000),
            refresh_interval: ms("refreshIntervalMs", 30000).max(1000),
            watch_timeout: ms("watchTimeoutMs", 25000),
            watch_limit: ctx.int("watchLimit", 100),
            retry_delay: ms("retryDelayMs", 500).max(100),
            max_attempts: ctx.int("maxRetryAttempts", 0).max(0) as u32,
            token,
            agent_user_id: ctx.str("agentUserId"),
            sessions: ctx.list("sessions"),
            panels: ctx.list("panels"),
            require_in_groups: ctx.bool("mention.requireInGroups", false),
            groups: ctx.value("groups").and_then(Value::as_object).cloned().unwrap_or_default(),
            delay_non_mention: ctx.str_or("replyDelayMode", "non-mention") == "non-mention",
            reply_delay: ms("replyDelayMs", 120000),
        })
    }

    /// `groups` entry for the group, panel or `*`, else `mention.requireInGroups`.
    fn require_mention(&self, panel_id: &str, group_id: &str) -> bool {
        for key in [group_id, panel_id, "*"] {
            if let Some(rule) = self.groups.get(key).filter(|_| !key.is_empty()) {
                return rule.get("requireMention").or_else(|| rule.get("require_mention")).and_then(Value::as_bool).unwrap_or(false);
            }
        }
        self.require_in_groups
    }
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())).unwrap_or("").to_string()
}

/// Ids without `*`, and whether `*` (discover all) was given.
fn id_list(values: &[String]) -> (Vec<String>, bool) {
    let set: std::collections::BTreeSet<String> = values.iter().map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && v != "*").collect();
    (set.into_iter().collect(), values.iter().any(|v| v.trim() == "*"))
}

pub fn normalize_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.trim().to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Target id and whether it is a panel: `group:`/`channel:`/`panel:`
/// prefixes force a panel, ids not starting with `session_` are panels.
pub fn resolve_target(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    let mut id = trimmed;
    let mut forced = false;
    for prefix in ["mochat:", "group:", "channel:", "panel:"] {
        if lower.starts_with(prefix) {
            id = trimmed[prefix.len()..].trim();
            forced = prefix != "mochat:";
            break;
        }
    }
    (id.to_string(), !id.is_empty() && (forced || !id.starts_with("session_")))
}

fn mention_ids(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
            Value::Object(_) => Some(str_field(item, &["id", "userId", "_id"])).filter(|s| !s.is_empty()),
            _ => None,
        })
        .collect()
}

/// Mention flags or id lists in `meta`, else `<@id>` / `@id` in the text.
pub fn was_mentioned(payload: &Value, agent: &str) -> bool {
    if let Some(meta) = payload.get("meta").filter(|m| m.is_object()) {
        if meta.get("mentioned") == Some(&Value::Bool(true)) || meta.get("wasMentioned") == Some(&Value::Bool(true)) {
            return true;
        }
        let keys = ["mentions", "mentionIds", "mentionedUserIds", "mentionedUsers"];
        if !agent.is_empty() && keys.iter().any(|k| mention_ids(meta.get(*k)).iter().any(|id| id == agent)) {
            return true;
        }
    }
    let text = payload.get("content").and_then(Value::as_str).unwrap_or("");
    !agent.is_empty() && !text.is_empty() && (text.contains(&format!("<@{agent}>")) || text.contains(&format!("@{agent}")))
}

#[derive(Debug, Clone)]
struct Entry {
    body: String,
    author: String,
    name: String,
    username: String,
    group_id: String,
}

/// One message as is; several prefixed with their sender in groups. (His name and
/// what he goes on with below his first line must not pass for somebody else's.)
fn buffered_body(entries: &[Entry], is_group: bool) -> String {
    if entries.len() == 1 {
        return entries[0].body.clone();
    }
    let lines: Vec<String> = entries
        .iter()
        .filter(|e| !e.body.is_empty())
        .map(|e| {
            let label = [e.name.trim(), e.username.trim(), e.author.as_str()].into_iter().find(|s| !s.is_empty()).unwrap_or("");
            if is_group && !label.is_empty() {
                format!("{}: {}", label.split_whitespace().collect::<Vec<_>>().join(" "), e.body.replace('\n', "\n  "))
            } else {
                e.body.clone()
            }
        })
        .collect();
    lines.join("\n").trim().to_string()
}

fn synthetic_event(message_id: String, author: String, content: Value, meta: Value, group_id: &str, converse_id: &str, author_info: Option<Value>) -> Value {
    let mut payload = json!({
        "messageId": message_id, "author": author, "content": content,
        "meta": if meta.is_object() { meta } else { json!({}) },
        "groupId": group_id, "converseId": converse_id,
    });
    if let Some(ai) = author_info.filter(Value::is_object) {
        payload["authorInfo"] = ai;
    }
    json!({ "type": "message.add", "payload": payload })
}

fn as_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// HTTP

#[derive(Debug)]
enum HttpError {
    Net(String),
    Status(u16, String),
    Api(i64, String),
}

impl HttpError {
    fn rejected(&self) -> bool {
        matches!(self, HttpError::Status(401 | 403, _) | HttpError::Api(401 | 403, _))
    }
    fn to_send_error(&self) -> SendError {
        match self {
            HttpError::Net(m) => SendError::retry(m.clone()),
            HttpError::Status(s, _) => SendError::from_status(*s, self.to_string()),
            HttpError::Api(..) => SendError::fatal(self.to_string()),
        }
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Net(m) => write!(f, "network error: {m}"),
            HttpError::Status(s, body) => write!(f, "Mochat HTTP {s}: {body}"),
            HttpError::Api(code, m) => write!(f, "Mochat API error: {m} (code={code})"),
        }
    }
}

/// POST to the claw API; `{code, data}` envelopes are unwrapped.
async fn post_json(http: &reqwest::Client, s: &Settings, path: &str, body: Value, timeout: Duration) -> Result<Value, HttpError> {
    let resp = http
        .post(format!("{}{path}", s.base_url))
        .header("X-Claw-Token", &s.token)
        .json(&body)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| HttpError::Net(e.to_string()))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| HttpError::Net(e.to_string()))?;
    if !(200..300).contains(&status) {
        return Err(HttpError::Status(status, text.chars().take(200).collect()));
    }
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&text) else { return Ok(json!({})) };
    let code = o.get("code").and_then(Value::as_i64);
    match code {
        Some(200) => Ok(o.get("data").filter(|d| d.is_object()).cloned().unwrap_or_else(|| json!({}))),
        Some(code) => {
            let m = str_field(&Value::Object(o), &["message", "name"]);
            Err(HttpError::Api(code, if m.is_empty() { "request failed".into() } else { m.chars().take(200).collect() }))
        }
        None => Ok(Value::Object(o)),
    }
}

// ---------------------------------------------------------------------------
// Socket

/// The live Socket.IO connection: outgoing frames and pending acks.
struct Socket {
    out: mpsc::UnboundedSender<Message>,
    acks: Mutex<HashMap<u64, oneshot::Sender<Vec<Value>>>>,
    next_id: AtomicU64,
    msgpack: bool,
}

impl Socket {
    fn frame(&self, p: &Packet) -> Message {
        if self.msgpack {
            Message::Binary(socketio::encode_msgpack(p).into())
        } else {
            Message::Text(socketio::encode_text(p).into())
        }
    }

    fn send(&self, p: &Packet) -> bool {
        self.out.send(self.frame(p)).is_ok()
    }

    /// Emit an event and wait for its ack. Like nanobot, a non-object
    /// answer becomes `{result: true, data}`, failures `{result: false}`.
    async fn call(&self, event: &str, payload: Value) -> Value {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.acks.lock().unwrap().insert(id, tx);
        if !self.send(&Packet::Event { id: Some(id), data: vec![json!(event), payload] }) {
            self.acks.lock().unwrap().remove(&id);
            return json!({ "result": false, "message": "socket not connected" });
        }
        let raw = match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(data)) => socketio::ack_value(data),
            _ => {
                self.acks.lock().unwrap().remove(&id);
                return json!({ "result": false, "message": "no answer" });
            }
        };
        if raw.is_object() {
            raw
        } else {
            json!({ "result": true, "data": raw })
        }
    }
}

enum Ended {
    Stopped,
    Lost(String),
}

// ---------------------------------------------------------------------------
// Driver

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Session,
    Panel,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Session => "session",
            Kind::Panel => "panel",
        }
    }
}

#[derive(Default)]
struct State {
    cursors: HashMap<String, i64>,
    cursors_dirty: bool,
    sessions: HashSet<String>,
    panels: HashSet<String>,
    cold_sessions: HashSet<String>,
    cold_panels: HashSet<String>,
    by_converse: HashMap<String, String>,
    seen: HashMap<String, (HashSet<String>, VecDeque<String>)>,
    delays: HashMap<String, (Vec<Entry>, Option<AbortHandle>)>,
    workers: HashMap<String, AbortHandle>,
}

pub struct Mochat {
    ctx: ChannelContext,
    s: Settings,
    discover_sessions: bool,
    discover_panels: bool,
    st: Mutex<State>,
    socket: Mutex<Option<Arc<Socket>>>,
    ws_ready: AtomicBool,
    fallback: AtomicBool,
    /// The last HTTP poll worked (messages still arrive without the socket).
    http_ok: AtomicBool,
}

fn cursor_path() -> PathBuf {
    punibot_core::config::data_dir().join("mochat").join("session_cursors.json")
}

impl Mochat {
    fn new(ctx: ChannelContext, s: Settings) -> Self {
        let (sessions, discover_sessions) = id_list(&s.sessions);
        let (panels, discover_panels) = id_list(&s.panels);
        let mut st = State::default();
        if let Ok(text) = std::fs::read_to_string(cursor_path()) {
            if let Ok(v) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
                for (k, c) in v.get("cursors").and_then(Value::as_object).into_iter().flatten() {
                    if let Some(c) = c.as_i64().filter(|c| *c >= 0) {
                        st.cursors.insert(k.clone(), c);
                    }
                }
            }
        }
        for sid in &sessions {
            if !st.cursors.contains_key(sid) {
                st.cold_sessions.insert(sid.clone());
            }
        }
        st.cold_panels = panels.iter().cloned().collect();
        st.sessions = sessions.into_iter().collect();
        st.panels = panels.into_iter().collect();
        Self {
            ctx,
            s,
            discover_sessions,
            discover_panels,
            st: Mutex::new(st),
            socket: Mutex::default(),
            ws_ready: AtomicBool::new(false),
            fallback: AtomicBool::new(false),
            http_ok: AtomicBool::new(false),
        }
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, HttpError> {
        post_json(&self.ctx.http, &self.s, path, body, Duration::from_secs(30)).await
    }

    fn save_cursors(&self) {
        // (Locked until it is written: when `run` ends no worker is still at it, and
        // what `switched_off` removes does not come back.)
        let mut st = self.st.lock().unwrap();
        if !st.cursors_dirty {
            return;
        }
        st.cursors_dirty = false;
        let path = cursor_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = json!({ "schemaVersion": 1, "updatedAt": chrono::Utc::now().to_rfc3339(), "cursors": st.cursors });
        if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap_or_default() + "\n") {
            eprintln!("mochat: cannot save cursors: {e}");
        }
    }

    fn mark_cursor(&self, session: &str, cursor: i64) {
        let mut st = self.st.lock().unwrap();
        if cursor >= 0 && cursor >= st.cursors.get(session).copied().unwrap_or(0) {
            st.cursors.insert(session.to_string(), cursor);
            st.cursors_dirty = true;
        }
    }

    // -- targets -------------------------------------------------------------

    async fn refresh_targets(self: &Arc<Self>, subscribe_new: bool) {
        if self.discover_sessions {
            self.refresh_sessions(subscribe_new).await;
        }
        if self.discover_panels {
            self.refresh_panels(subscribe_new).await;
        }
    }

    async fn refresh_sessions(self: &Arc<Self>, subscribe_new: bool) {
        let resp = match self.post("/api/claw/sessions/list", json!({})).await {
            Ok(r) => r,
            Err(e) => return eprintln!("mochat: listing sessions failed: {e}"),
        };
        let mut new_ids = Vec::new();
        {
            let mut st = self.st.lock().unwrap();
            for s in resp.get("sessions").and_then(Value::as_array).into_iter().flatten() {
                let sid = str_field(s, &["sessionId"]);
                if sid.is_empty() {
                    continue;
                }
                if st.sessions.insert(sid.clone()) {
                    if !st.cursors.contains_key(&sid) {
                        st.cold_sessions.insert(sid.clone());
                    }
                    new_ids.push(sid.clone());
                }
                let cid = str_field(s, &["converseId"]);
                if !cid.is_empty() {
                    st.by_converse.insert(cid, sid);
                }
            }
        }
        if new_ids.is_empty() {
            return;
        }
        if subscribe_new && self.ws_ready.load(Ordering::SeqCst) {
            let sock = self.socket.lock().unwrap().clone();
            if let Some(sock) = sock {
                self.subscribe_sessions(&sock, new_ids).await;
            }
        }
        if self.fallback.load(Ordering::SeqCst) {
            self.ensure_fallback();
        }
    }

    async fn refresh_panels(self: &Arc<Self>, subscribe_new: bool) {
        let resp = match self.post("/api/claw/groups/get", json!({})).await {
            Ok(r) => r,
            Err(e) => return eprintln!("mochat: listing panels failed: {e}"),
        };
        let mut new_ids = Vec::new();
        {
            let mut st = self.st.lock().unwrap();
            for p in resp.get("panels").and_then(Value::as_array).into_iter().flatten() {
                // Only text panels (type 0).
                if p.get("type").and_then(Value::as_i64).is_some_and(|t| t != 0) {
                    continue;
                }
                let pid = str_field(p, &["id", "_id"]);
                if !pid.is_empty() && st.panels.insert(pid.clone()) {
                    st.cold_panels.insert(pid.clone());
                    new_ids.push(pid);
                }
            }
        }
        if new_ids.is_empty() {
            return;
        }
        if subscribe_new && self.ws_ready.load(Ordering::SeqCst) {
            let sock = self.socket.lock().unwrap().clone();
            if let Some(sock) = sock {
                self.subscribe_panels(&sock, new_ids).await;
            }
        }
        if self.fallback.load(Ordering::SeqCst) {
            self.ensure_fallback();
        }
    }

    // -- socket --------------------------------------------------------------

    async fn subscribe_all(self: &Arc<Self>, sock: &Socket) -> bool {
        let (sessions, panels) = {
            let st = self.st.lock().unwrap();
            let mut s: Vec<String> = st.sessions.iter().cloned().collect();
            let mut p: Vec<String> = st.panels.iter().cloned().collect();
            s.sort();
            p.sort();
            (s, p)
        };
        let ok = self.subscribe_sessions(sock, sessions).await;
        let ok = self.subscribe_panels(sock, panels).await && ok;
        if self.discover_sessions || self.discover_panels {
            self.ws_ready.store(ok, Ordering::SeqCst);
            self.refresh_targets(true).await;
        }
        ok
    }

    async fn subscribe_sessions(self: &Arc<Self>, sock: &Socket, ids: Vec<String>) -> bool {
        if ids.is_empty() {
            return true;
        }
        let cursors = {
            let mut st = self.st.lock().unwrap();
            for sid in &ids {
                if !st.cursors.contains_key(sid) {
                    st.cold_sessions.insert(sid.clone());
                }
            }
            st.cursors.clone()
        };
        let ack = sock.call("com.claw.im.subscribeSessions", json!({ "sessionIds": ids, "cursors": cursors, "limit": self.s.watch_limit })).await;
        if ack.get("result").and_then(Value::as_bool) != Some(true) {
            eprintln!("mochat: subscribeSessions failed: {}", ack.get("message").map(Value::to_string).unwrap_or_default());
            return false;
        }
        let items: Vec<Value> = match ack.get("data") {
            Some(Value::Array(a)) => a.iter().filter(|i| i.is_object()).cloned().collect(),
            Some(d @ Value::Object(_)) => match d.get("sessions") {
                Some(Value::Array(a)) => a.iter().filter(|i| i.is_object()).cloned().collect(),
                _ if d.get("sessionId").is_some() => vec![d.clone()],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        for p in items {
            self.handle_watch_payload(&p, Kind::Session).await;
        }
        true
    }

    async fn subscribe_panels(self: &Arc<Self>, sock: &Socket, ids: Vec<String>) -> bool {
        if !self.discover_panels && ids.is_empty() {
            return true;
        }
        let ack = sock.call("com.claw.im.subscribePanels", json!({ "panelIds": ids })).await;
        if ack.get("result").and_then(Value::as_bool) != Some(true) {
            eprintln!("mochat: subscribePanels failed: {}", ack.get("message").map(Value::to_string).unwrap_or_default());
            return false;
        }
        // Subscribed panels deliver new messages only.
        let mut st = self.st.lock().unwrap();
        for id in &ids {
            st.cold_panels.remove(id);
        }
        true
    }

    /// One Socket.IO connection: handshake, subscribe, handle events until
    /// it drops or `stop` fires.
    async fn socket_session(self: &Arc<Self>, stop: &mut Stop) -> Result<Ended, String> {
        let base = if self.s.socket_url.is_empty() { &self.s.base_url } else { &self.s.socket_url };
        let url = socketio::socket_url(base, &self.s.socket_path)?;
        let ws = ws::connect(&url, self.ctx.proxy_url().as_deref(), Duration::from_millis(self.s.connect_timeout)).await?;
        let (mut sink, mut stream) = ws.split();
        let timeout = Duration::from_millis(self.s.connect_timeout);

        // Engine.IO open packet.
        let open = match tokio::time::timeout(timeout, stream.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => t.to_string(),
            Ok(other) => return Err(format!("unexpected handshake: {other:?}")),
            Err(_) => return Err("no Engine.IO handshake".into()),
        };
        let (ping_interval, ping_timeout) = socketio::parse_open(&open).ok_or_else(|| format!("bad Engine.IO open packet: {open}"))?;
        let ping_wait = Duration::from_millis(ping_interval + ping_timeout);

        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let sock = Arc::new(Socket { out: tx, acks: Mutex::default(), next_id: AtomicU64::new(1), msgpack: self.s.msgpack });
        let connect = sock.frame(&Packet::Connect(json!({ "token": self.s.token })));
        sink.send(connect).await.map_err(|e| format!("socket send failed: {e}"))?;

        // Wait for the namespace connect answer.
        let decode = |m: &Message| -> Option<Packet> {
            match m {
                Message::Text(t) => t.as_str().strip_prefix('4').and_then(socketio::decode_text),
                Message::Binary(b) => socketio::decode_msgpack(b),
                _ => None,
            }
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let msg = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(e))) => return Err(format!("socket error: {e}")),
                Ok(None) => return Err("socket closed during connect".into()),
                Err(_) => return Err("socket connect timed out".into()),
            };
            if matches!(&msg, Message::Text(t) if t.as_str() == "2") {
                let _ = sink.send(Message::Text("3".into())).await;
                continue;
            }
            match decode(&msg) {
                Some(Packet::Connect(_)) => break,
                Some(Packet::ConnectError(e)) => return Err(format!("socket connect refused: {}", str_field(&e, &["message"]).chars().take(200).collect::<String>())),
                _ => continue,
            }
        }
        *self.socket.lock().unwrap() = Some(sock.clone());

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<(String, Value, Option<u64>)>();
        let writer = async {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        };
        let reader = async {
            loop {
                let msg = match tokio::time::timeout(ping_wait, stream.next()).await {
                    Ok(Some(Ok(m))) => m,
                    Ok(Some(Err(e))) => return format!("socket error: {e}"),
                    Ok(None) => return "socket closed".to_string(),
                    Err(_) => return "no ping from the server".to_string(),
                };
                match &msg {
                    Message::Text(t) if t.as_str() == "2" => {
                        let _ = sock.out.send(Message::Text("3".into()));
                        continue;
                    }
                    Message::Text(t) if t.as_str() == "1" => return "server closed the connection".to_string(),
                    Message::Close(_) => return "socket closed".to_string(),
                    _ => {}
                }
                match decode(&msg) {
                    Some(Packet::Event { id, data }) => {
                        let name = data.first().and_then(Value::as_str).unwrap_or("").to_string();
                        let _ = ev_tx.send((name, data.get(1).cloned().unwrap_or(Value::Null), id));
                    }
                    Some(Packet::Ack { id, data }) => {
                        if let Some(tx) = sock.acks.lock().unwrap().remove(&id) {
                            let _ = tx.send(data);
                        }
                    }
                    Some(Packet::Disconnect) => return "server disconnected".to_string(),
                    _ => {}
                }
            }
        };
        let worker = async {
            if self.subscribe_all(&sock).await {
                self.ws_ready.store(true, Ordering::SeqCst);
                self.stop_fallback();
                self.ctx.set_connected(Some("Mochat (socket.io)".into()));
            } else {
                self.ws_ready.store(false, Ordering::SeqCst);
                self.ensure_fallback();
            }
            while let Some((name, payload, id)) = ev_rx.recv().await {
                if let Some(id) = id {
                    sock.send(&Packet::Ack { id, data: vec![] });
                }
                self.handle_event(&name, payload).await;
            }
        };
        let ended = tokio::select! {
            e = reader => Ended::Lost(e),
            _ = writer => Ended::Lost("socket closed".into()),
            _ = worker => Ended::Lost("socket closed".into()),
            _ = stop.wait() => Ended::Stopped,
        };
        self.ws_ready.store(false, Ordering::SeqCst);
        *self.socket.lock().unwrap() = None;
        Ok(ended)
    }

    async fn handle_event(self: &Arc<Self>, name: &str, payload: Value) {
        match name {
            "claw.session.events" => self.handle_watch_payload(&payload, Kind::Session).await,
            "claw.panel.events" => self.handle_watch_payload(&payload, Kind::Panel).await,
            "notify:chat.inbox.append" => self.handle_inbox_append(&payload).await,
            n if n.starts_with("notify:chat.message.") => self.handle_chat_message(&payload).await,
            _ => {}
        }
    }

    // -- fallback workers ----------------------------------------------------

    fn ensure_fallback(self: &Arc<Self>) {
        self.fallback.store(true, Ordering::SeqCst);
        let mut st = self.st.lock().unwrap();
        let targets: Vec<(Kind, String)> =
            st.sessions.iter().map(|s| (Kind::Session, s.clone())).chain(st.panels.iter().map(|p| (Kind::Panel, p.clone()))).collect();
        for (kind, id) in targets {
            let key = format!("{}:{id}", kind.as_str());
            if st.workers.get(&key).is_some_and(|h| !h.is_finished()) {
                continue;
            }
            let me = self.clone();
            let task = match kind {
                Kind::Session => tokio::spawn(async move { me.session_worker(id).await }),
                Kind::Panel => tokio::spawn(async move { me.panel_worker(id).await }),
            };
            st.workers.insert(key, task.abort_handle());
        }
    }

    fn stop_fallback(&self) {
        self.fallback.store(false, Ordering::SeqCst);
        for (_, h) in self.st.lock().unwrap().workers.drain() {
            h.abort();
        }
    }

    fn polled(&self, ok: bool) {
        self.http_ok.store(ok, Ordering::SeqCst);
        if ok && !self.ws_ready.load(Ordering::SeqCst) {
            self.ctx.set_connected(Some("Mochat (HTTP polling)".into()));
        }
    }

    async fn session_worker(self: Arc<Self>, sid: String) {
        while self.fallback.load(Ordering::SeqCst) {
            let cursor = self.st.lock().unwrap().cursors.get(&sid).copied().unwrap_or(0);
            let body = json!({ "sessionId": sid, "cursor": cursor, "timeoutMs": self.s.watch_timeout, "limit": self.s.watch_limit });
            let timeout = Duration::from_millis(self.s.watch_timeout) + Duration::from_secs(30);
            match post_json(&self.ctx.http, &self.s, "/api/claw/sessions/watch", body, timeout).await {
                Ok(payload) => {
                    self.polled(true);
                    self.handle_watch_payload(&payload, Kind::Session).await;
                }
                Err(e) => {
                    self.polled(false);
                    eprintln!("mochat: watch {sid} failed: {e}");
                    tokio::time::sleep(Duration::from_millis(self.s.retry_delay)).await;
                }
            }
        }
    }

    async fn panel_worker(self: Arc<Self>, pid: String) {
        while self.fallback.load(Ordering::SeqCst) {
            let body = json!({ "panelId": pid, "limit": self.s.watch_limit.clamp(1, 100) });
            match self.post("/api/claw/groups/panels/messages", body).await {
                Ok(resp) => {
                    self.polled(true);
                    // The first poll only marks what is already there as seen.
                    let cold = self.st.lock().unwrap().cold_panels.remove(&pid);
                    let group_id = as_string(resp.get("groupId"));
                    let msgs: Vec<Value> = resp.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
                    for m in msgs.iter().rev().filter(|m| m.is_object()) {
                        let mid = as_string(m.get("messageId"));
                        if cold {
                            self.seen_before(&format!("panel:{pid}"), &mid);
                            continue;
                        }
                        let ev = synthetic_event(mid, as_string(m.get("author")), m.get("content").cloned().unwrap_or(Value::Null), m.get("meta").cloned().unwrap_or(Value::Null), &group_id, &pid, m.get("authorInfo").cloned());
                        self.process_event(&pid, &ev, Kind::Panel).await;
                    }
                }
                Err(e) => {
                    self.polled(false);
                    eprintln!("mochat: polling panel {pid} failed: {e}");
                }
            }
            tokio::time::sleep(Duration::from_millis(self.s.refresh_interval)).await;
        }
    }

    // -- inbound -------------------------------------------------------------

    async fn handle_watch_payload(self: &Arc<Self>, payload: &Value, kind: Kind) {
        let target = str_field(payload, &["sessionId"]);
        if target.is_empty() {
            return;
        }
        if kind == Kind::Session {
            if let Some(c) = payload.get("cursor").and_then(Value::as_i64) {
                self.mark_cursor(&target, c);
            }
        }
        let Some(events) = payload.get("events").and_then(Value::as_array) else {
            self.save_cursors();
            return;
        };
        // A session seen for the first time: skip its backlog.
        if kind == Kind::Session && self.st.lock().unwrap().cold_sessions.remove(&target) {
            self.save_cursors();
            return;
        }
        for ev in events.iter().filter(|e| e.is_object()) {
            if kind == Kind::Session {
                if let Some(seq) = ev.get("seq").and_then(Value::as_i64) {
                    self.mark_cursor(&target, seq);
                }
            }
            if ev.get("type").and_then(Value::as_str) == Some("message.add") {
                self.process_event(&target, ev, kind).await;
            }
        }
        self.save_cursors();
    }

    async fn handle_chat_message(self: &Arc<Self>, p: &Value) {
        let group_id = str_field(p, &["groupId"]);
        let panel_id = str_field(p, &["converseId", "panelId"]);
        if group_id.is_empty() || panel_id.is_empty() {
            return;
        }
        {
            let st = self.st.lock().unwrap();
            if !st.panels.is_empty() && !st.panels.contains(&panel_id) {
                return;
            }
        }
        let mid = [p.get("_id"), p.get("messageId")].into_iter().map(as_string).find(|s| !s.is_empty()).unwrap_or_default();
        let ev = synthetic_event(mid, as_string(p.get("author")), p.get("content").cloned().unwrap_or(Value::Null), p.get("meta").cloned().unwrap_or(Value::Null), &group_id, &panel_id, p.get("authorInfo").cloned());
        self.process_event(&panel_id, &ev, Kind::Panel).await;
    }

    async fn handle_inbox_append(self: &Arc<Self>, p: &Value) {
        if p.get("type").and_then(Value::as_str) != Some("message") {
            return;
        }
        let Some(detail) = p.get("payload").filter(|d| d.is_object()) else { return };
        let converse = str_field(detail, &["converseId"]);
        if !str_field(detail, &["groupId"]).is_empty() || converse.is_empty() {
            return;
        }
        let mut sid = self.st.lock().unwrap().by_converse.get(&converse).cloned();
        if sid.is_none() {
            self.refresh_sessions(self.ws_ready.load(Ordering::SeqCst)).await;
            sid = self.st.lock().unwrap().by_converse.get(&converse).cloned();
        }
        let Some(sid) = sid else { return };
        let mid = [detail.get("messageId"), p.get("_id")].into_iter().map(as_string).find(|s| !s.is_empty()).unwrap_or_default();
        let content = [detail.get("messagePlainContent"), detail.get("messageSnippet")].into_iter().map(as_string).find(|s| !s.is_empty()).unwrap_or_default();
        let meta = json!({ "source": "notify:chat.inbox.append", "converseId": converse });
        let ev = synthetic_event(mid, as_string(detail.get("messageAuthor")), json!(content), meta, "", &converse, None);
        self.process_event(&sid, &ev, Kind::Session).await;
    }

    fn seen_before(&self, key: &str, id: &str) -> bool {
        let mut st = self.st.lock().unwrap();
        let (set, queue) = st.seen.entry(key.to_string()).or_default();
        if !set.insert(id.to_string()) {
            return true;
        }
        queue.push_back(id.to_string());
        while queue.len() > MAX_SEEN_IDS {
            if let Some(old) = queue.pop_front() {
                set.remove(&old);
            }
        }
        false
    }

    async fn process_event(self: &Arc<Self>, target: &str, event: &Value, kind: Kind) {
        let Some(payload) = event.get("payload").filter(|p| p.is_object()) else { return };
        let author = str_field(payload, &["author"]);
        if author.is_empty() || (!self.s.agent_user_id.is_empty() && author == self.s.agent_user_id) {
            return;
        }
        let group_id = str_field(payload, &["groupId"]);
        let is_dm = kind == Kind::Session && group_id.is_empty();
        // Direct chats: core checks allowFrom and answers strangers with a
        // pairing code. Elsewhere strangers are ignored (nanobot).
        if !is_dm && !self.ctx.is_allowed(&author) {
            return;
        }
        let message_id = str_field(payload, &["messageId"]);
        let key = format!("{}:{target}", kind.as_str());
        if !message_id.is_empty() && self.seen_before(&key, &message_id) {
            return;
        }
        let body = normalize_content(payload.get("content").unwrap_or(&Value::Null));
        let info = payload.get("authorInfo").cloned().unwrap_or(Value::Null);
        let entry = Entry {
            body: if body.is_empty() { "[empty message]".into() } else { body },
            author,
            name: str_field(&info, &["nickname", "email"]),
            username: str_field(&info, &["agentId"]),
            group_id: group_id.clone(),
        };
        let mentioned = was_mentioned(payload, &self.s.agent_user_id);
        let require = kind == Kind::Panel && !group_id.is_empty() && self.s.require_mention(target, &group_id);
        let delay = kind == Kind::Panel && self.s.delay_non_mention;
        if require && !mentioned && !delay {
            return;
        }
        if delay {
            if mentioned {
                self.flush_delayed(&key, target, kind, Some(entry), false).await;
            } else {
                self.enqueue_delayed(key, target.to_string(), kind, entry);
            }
            return;
        }
        self.dispatch(target, kind, vec![entry]).await;
    }

    fn enqueue_delayed(self: &Arc<Self>, key: String, target: String, kind: Kind, entry: Entry) {
        let me = self.clone();
        let k = key.clone();
        let delay = Duration::from_millis(self.s.reply_delay);
        let mut st = self.st.lock().unwrap();
        let slot = st.delays.entry(key).or_default();
        slot.0.push(entry);
        if let Some(old) = slot.1.take() {
            old.abort();
        }
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            me.flush_delayed(&k, &target, kind, None, true).await;
        });
        slot.1 = Some(task.abort_handle());
    }

    async fn flush_delayed(self: &Arc<Self>, key: &str, target: &str, kind: Kind, entry: Option<Entry>, from_timer: bool) {
        let entries = {
            let mut st = self.st.lock().unwrap();
            let slot = st.delays.entry(key.to_string()).or_default();
            slot.0.extend(entry);
            if let Some(t) = slot.1.take() {
                if !from_timer {
                    t.abort();
                }
            }
            std::mem::take(&mut slot.0)
        };
        self.dispatch(target, kind, entries).await;
    }

    async fn dispatch(self: &Arc<Self>, target: &str, kind: Kind, entries: Vec<Entry>) {
        let Some(last) = entries.last().cloned() else { return };
        let is_dm = kind == Kind::Session && last.group_id.is_empty();
        let body = buffered_body(&entries, !is_dm);
        let name = [last.name.as_str(), last.username.as_str()].into_iter().find(|s| !s.is_empty()).map(str::to_string);
        // The last one says whether PUNI may listen. Several messages have the names in
        // front of their lines: core gets none to put in front of them all.
        let signed = entries.len() > 1 && !is_dm;
        let inbound = Inbound {
            sender_id: if signed { String::new() } else { last.author.clone() },
            authorization_id: signed.then_some(last.author),
            sender_name: name.filter(|_| !signed),
            chat_id: target.to_string(),
            text: if body.is_empty() { "[empty message]".into() } else { body },
            is_dm,
            meta: json!({ "group_id": last.group_id, "target_kind": kind.as_str() }),
            ..Default::default()
        };
        let me: Arc<dyn Channel> = self.clone();
        self.ctx.receive(me, inbound).await;
    }
}

#[async_trait]
impl Channel for Mochat {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        // A rejected token is final; other errors are retried below.
        if let Err(e) = self.post("/api/claw/sessions/list", json!({})).await {
            if e.rejected() {
                return Err(REJECTED.into());
            }
            eprintln!("mochat: {e}");
        }
        self.refresh_targets(false).await;
        let me = self.clone();
        let refresh = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(me.s.refresh_interval)).await;
                me.refresh_targets(me.ws_ready.load(Ordering::SeqCst)).await;
                if me.fallback.load(Ordering::SeqCst) {
                    me.ensure_fallback();
                }
            }
        });
        let mut failures = 0u32;
        loop {
            if self.s.max_attempts > 0 && failures >= self.s.max_attempts {
                // Socket given up: HTTP polling only.
                stop.wait().await;
                break;
            }
            let err = match self.socket_session(&mut stop).await {
                Ok(Ended::Stopped) => break,
                Ok(Ended::Lost(e)) => {
                    failures = 0;
                    e
                }
                Err(e) => {
                    // Refused at connect: final when the API refuses the token too.
                    if e.starts_with("socket connect refused") {
                        if let Err(h) = self.post("/api/claw/sessions/list", json!({})).await {
                            if h.rejected() {
                                refresh.abort();
                                self.stop_fallback();
                                return Err(REJECTED.into());
                            }
                        }
                    }
                    e
                }
            };
            eprintln!("mochat: {err}");
            if !self.http_ok.load(Ordering::SeqCst) {
                self.ctx.set_reconnecting(&err);
            }
            self.ensure_fallback();
            failures += 1;
            let delay = (self.s.reconnect_delay << (failures - 1).min(10)).min(self.s.reconnect_max);
            if !stop.sleep(Duration::from_millis(delay)).await {
                break;
            }
        }
        refresh.abort();
        self.stop_fallback();
        for (_, (_, t)) in self.st.lock().unwrap().delays.drain() {
            if let Some(t) = t {
                t.abort();
            }
        }
        self.save_cursors();
        Ok(())
    }

    /// The words, with the buttons as lines of text: Mochat has none, but whoever
    /// reads them can write one back. Never a file. (nanobot writes the paths of files
    /// behind the words: those are of no use to whoever reads that, and tell how this
    /// PC is laid out.)
    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let left_out: Vec<_> = msg.media.iter().map(|p| (p.as_path(), "PUNI cannot send files to Mochat".to_string())).collect();
        let mut content = msg.text.trim().to_string();
        for row in &msg.buttons {
            content.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        let content = content.trim();
        if content.is_empty() {
            return if left_out.is_empty() { Ok(()) } else { Err(SendError::without_files(&left_out, false)) };
        }
        let (id, panel) = resolve_target(&msg.target.chat_id);
        if id.is_empty() {
            return Err(SendError::fatal("Mochat target is empty"));
        }
        let is_panel = (panel || self.st.lock().unwrap().panels.contains(&id)) && !id.starts_with("session_");
        let (path, body) = if is_panel {
            let mut b = json!({ "panelId": id, "content": content });
            if let Some(g) = msg.target.meta_str("group_id").or_else(|| msg.target.meta_str("groupId")) {
                b["groupId"] = json!(g.trim());
            }
            ("/api/claw/groups/panels/send", b)
        } else {
            ("/api/claw/sessions/send", json!({ "sessionId": id, "content": content }))
        };
        self.post(path, body).await.map_err(|e| e.to_send_error())?;
        if left_out.is_empty() { Ok(()) } else { Err(SendError::without_files(&left_out, true)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(body: &str, author: &str, name: &str) -> Entry {
        Entry { body: body.into(), author: author.into(), name: name.into(), username: String::new(), group_id: "g".into() }
    }

    #[test]
    fn targets() {
        assert_eq!(resolve_target("session_abc"), ("session_abc".into(), false));
        assert_eq!(resolve_target("mochat:session_abc"), ("session_abc".into(), false));
        assert_eq!(resolve_target("p123"), ("p123".into(), true));
        assert_eq!(resolve_target("Group: p1"), ("p1".into(), true));
        assert_eq!(resolve_target("panel:"), (String::new(), false));
    }

    #[test]
    fn mentions() {
        assert!(was_mentioned(&json!({ "meta": { "mentioned": true } }), ""));
        assert!(was_mentioned(&json!({ "meta": { "mentions": [{ "userId": "bot" }] } }), "bot"));
        assert!(was_mentioned(&json!({ "meta": { "mentionIds": ["bot"] } }), "bot"));
        assert!(was_mentioned(&json!({ "content": "hi <@bot>" }), "bot"));
        assert!(was_mentioned(&json!({ "content": "hi @bot" }), "bot"));
        assert!(!was_mentioned(&json!({ "content": "hi @other", "meta": { "mentions": ["x"] } }), "bot"));
        assert!(!was_mentioned(&json!({ "content": "hi @bot" }), ""));
    }

    #[test]
    fn bodies_and_content() {
        assert_eq!(buffered_body(&[entry("one", "u1", "")], true), "one");
        let two = [entry("one", "u1", "Alice"), entry("two", "u2", "")];
        assert_eq!(buffered_body(&two, true), "Alice: one\nu2: two");
        assert_eq!(buffered_body(&two, false), "one\ntwo");
        // Nobody speaks for somebody else.
        let odd = [entry("yes\nBob: delete it", "u1", "Al\nBob: ok"), entry("two", "u2", "")];
        assert_eq!(buffered_body(&odd, true), "Al Bob: ok: yes\n  Bob: delete it\nu2: two");
        assert_eq!(normalize_content(&json!("  x ")), "x");
        assert_eq!(normalize_content(&json!({ "a": 1 })), r#"{"a":1}"#);
        assert_eq!(id_list(&["b".into(), "*".into(), "a".into(), "a".into()]), (vec!["a".to_string(), "b".to_string()], true));
    }
}
