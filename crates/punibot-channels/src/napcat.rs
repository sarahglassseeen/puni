//! QQ through NapCat (OneBot v11), as nanobot does: a forward WebSocket
//! client to `wsUrl` (`Authorization: Bearer <accessToken>`). Events and
//! action calls share the socket; action responses are matched by `echo`.
//!
//! Chats are `private:<qq>` (DMs: unknown senders get a pairing code) and
//! `group:<id>`. In groups the bot answers when @-mentioned or replied to,
//! or always under `groupPolicy: "open"` (a number p in 0..1 answers other
//! messages with probability p); `groupPolicyOverrides` sets it per group.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop};
use serde_json::{json, Map, Value};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::util::{self, is_image, save_bytes};

const ACTION_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TEXT: usize = 4000;
const SEEN_IDS: usize = 2000;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "napcat"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let url = ctx.str_or("wsUrl", "ws://127.0.0.1:3001");
        if !url.starts_with("ws://") && !url.starts_with("wss://") {
            return Err(format!("wsUrl must start with ws:// or wss:// (got '{url}')"));
        }
        let policy = Policy::parse(ctx.value("groupPolicy")).unwrap_or(Policy::Mention);
        let overrides = match ctx.value("groupPolicyOverrides") {
            Some(Value::String(s)) => serde_json::from_str::<Map<String, Value>>(s).unwrap_or_default(),
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        let overrides = overrides.iter().filter_map(|(k, v)| Some((k.clone(), Policy::parse(Some(v))?))).collect();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Napcat {
            token: ctx.str("accessToken"),
            welcome: ctx.bool("welcomeNewMembers", true),
            max_image: ctx.int("maxImageBytes", 20 * 1024 * 1024).max(1) as u64,
            ctx,
            url,
            policy,
            overrides,
            http,
            out: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            self_id: AtomicI64::new(0),
            seen: Mutex::new(VecDeque::new()),
            bot_msgs: Mutex::new(VecDeque::new()),
            chats: Default::default(),
        }))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let url = ctx.str_or("wsUrl", "ws://127.0.0.1:3001");
        let mut ws = connect(&url, &ctx.str("accessToken")).await?;
        let echo = new_echo();
        let frame = json!({ "action": "get_login_info", "params": {}, "echo": echo }).to_string();
        ws.send(Message::text(frame)).await.map_err(|e| e.to_string())?;
        let resp = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(m) = ws.next().await {
                if let Ok(Message::Text(t)) = m {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        if v.get("echo").and_then(Value::as_str) == Some(echo.as_str()) {
                            return Ok(v);
                        }
                    }
                }
            }
            Err("NapCat closed the connection".to_string())
        })
        .await
        .map_err(|_| "NapCat did not answer get_login_info".to_string())??;
        let _ = ws.close(None).await;
        action_ok("get_login_info", &resp)?;
        Ok(login_detail(&resp["data"]))
    }
}

fn new_echo() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn login_detail(data: &Value) -> String {
    format!("QQ {} ({})", data.get("nickname").and_then(Value::as_str).unwrap_or("?"), id_str(data.get("user_id")).unwrap_or_default())
}

fn action_ok(action: &str, resp: &Value) -> Result<(), String> {
    let status = resp.get("status").and_then(Value::as_str).unwrap_or("");
    let retcode = resp.get("retcode").and_then(Value::as_i64).unwrap_or(0);
    if (!status.is_empty() && status != "ok") || retcode != 0 {
        let msg = resp.get("message").or(resp.get("wording")).and_then(Value::as_str).unwrap_or("");
        return Err(format!("NapCat {action} failed (status={status}, retcode={retcode}) {msg}").trim().to_string());
    }
    Ok(())
}

/// A QQ id as text (OneBot sends numbers, some builds strings).
fn id_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

fn id_num(v: Option<&Value>) -> Option<i64> {
    id_str(v)?.parse().ok()
}

async fn connect(url: &str, token: &str) -> Result<Ws, String> {
    let mut req = url.into_client_request().map_err(|e| format!("bad wsUrl: {e}"))?;
    if !token.is_empty() {
        let v = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| "accessToken has invalid characters".to_string())?;
        req.headers_mut().insert("Authorization", v);
    }
    let fut = tokio_tungstenite::connect_async_tls_with_config(req, None, false, Some(tokio_tungstenite::Connector::Rustls(tls_config())));
    match tokio::time::timeout(Duration::from_secs(15), fut).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(format!("cannot connect to NapCat at {url}: {e}")),
        Err(_) => Err(format!("cannot connect to NapCat at {url}: timed out")),
    }
}

fn tls_config() -> Arc<tokio_rustls::rustls::ClientConfig> {
    use tokio_rustls::rustls;
    static CFG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

// ---------------------------------------------------------------------------
// Message parsing

#[derive(Debug, Clone, Copy, PartialEq)]
enum Policy {
    Mention,
    Open,
    /// Answer other messages with this probability.
    Chance(f64),
}

impl Policy {
    fn parse(v: Option<&Value>) -> Option<Policy> {
        match v? {
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "mention" => Some(Policy::Mention),
                "open" => Some(Policy::Open),
                other => other.parse::<f64>().ok().filter(|p| (0.0..=1.0).contains(p)).map(Policy::Chance),
            },
            Value::Number(n) => n.as_f64().filter(|p| (0.0..=1.0).contains(p)).map(Policy::Chance),
            _ => None,
        }
    }

    fn allows(self, mentioned: bool, roll: f64) -> bool {
        mentioned
            || match self {
                Policy::Open => true,
                Policy::Mention => false,
                Policy::Chance(p) => roll < p,
            }
    }
}

fn cq_unescape(s: &str) -> String {
    s.replace("&#44;", ",").replace("&#91;", "[").replace("&#93;", "]").replace("&amp;", "&")
}

/// Message segments from the array format, or from a CQ-code string
/// (`hi [CQ:at,qq=123]`).
fn segments(message: Option<&Value>) -> Vec<Value> {
    match message {
        Some(Value::Array(a)) => a.iter().filter(|s| s.is_object()).cloned().collect(),
        Some(Value::String(s)) if !s.is_empty() => {
            let text = |t: &str| json!({ "type": "text", "data": { "text": cq_unescape(t) } });
            let mut out = Vec::new();
            let mut rest = s.as_str();
            while let Some(i) = rest.find("[CQ:") {
                let Some(j) = rest[i..].find(']') else { break };
                if i > 0 {
                    out.push(text(&rest[..i]));
                }
                let mut parts = rest[i + 4..i + j].split(',');
                let kind = parts.next().unwrap_or("").to_string();
                let data: Map<String, Value> =
                    parts.filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), Value::String(cq_unescape(v)))).collect();
                out.push(json!({ "type": kind, "data": data }));
                rest = &rest[i + j + 1..];
            }
            if !rest.is_empty() {
                out.push(text(rest));
            }
            out
        }
        _ => Vec::new(),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Parsed {
    text: String,
    /// (url, file name, declared size)
    images: Vec<(String, Option<String>, Option<u64>)>,
    mentioned_self: bool,
    reply_to: Option<i64>,
}

fn parse_segments(segs: &[Value], self_id: Option<i64>) -> Parsed {
    let mut p = Parsed::default();
    let mut parts: Vec<String> = Vec::new();
    for seg in segs {
        let data = seg.get("data").filter(|d| d.is_object()).cloned().unwrap_or(json!({}));
        match seg.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => parts.extend(data.get("text").and_then(Value::as_str).map(str::to_string)),
            "image" => {
                let url = data.get("url").and_then(Value::as_str).unwrap_or("");
                if url.starts_with("http://") || url.starts_with("https://") {
                    let size = id_str(data.get("file_size")).and_then(|s| s.parse().ok());
                    p.images.push((url.to_string(), data.get("file").and_then(Value::as_str).map(str::to_string), size));
                }
            }
            "at" => {
                let qq = id_str(data.get("qq")).unwrap_or_default();
                if self_id.is_some_and(|me| qq == me.to_string()) {
                    p.mentioned_self = true;
                } else {
                    parts.push(format!("@{qq}"));
                }
            }
            "reply" => p.reply_to = id_num(data.get("id")),
            "face" => parts.push(format!("[face:{}]", id_str(data.get("id")).unwrap_or_default())),
            _ => {}
        }
    }
    p.text = parts.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    p
}

/// Split a `private:<id>` / `group:<id>` chat id.
fn parse_chat(chat_id: &str) -> Option<(bool, i64)> {
    let (kind, id) = chat_id.split_once(':')?;
    let id = id.trim().parse().ok()?;
    match kind {
        "group" => Some((true, id)),
        "private" => Some((false, id)),
        _ => None,
    }
}

/// The segment for an outgoing file: images as `image`, other files as
/// NapCat's `file` segment; local files are inlined as base64 so NapCat may
/// run on another host.
fn media_segment(path: &Path) -> Result<Value, String> {
    let data = std::fs::read(path).map_err(|e| format!("cannot be read: {e}"))?;
    let file = format!("base64://{}", base64::engine::general_purpose::STANDARD.encode(data));
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
    Ok(if is_image(path) {
        json!({ "type": "image", "data": { "file": file } })
    } else {
        json!({ "type": "file", "data": { "file": file, "name": name } })
    })
}

fn push_bounded(q: &Mutex<VecDeque<i64>>, id: i64) {
    let mut q = q.lock().unwrap();
    q.push_back(id);
    while q.len() > SEEN_IDS {
        q.pop_front();
    }
}

fn random_unit() -> f64 {
    (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u64 << 53) as f64
}

// ---------------------------------------------------------------------------
// Driver

pub struct Napcat {
    ctx: ChannelContext,
    url: String,
    token: String,
    policy: Policy,
    overrides: HashMap<String, Policy>,
    welcome: bool,
    max_image: u64,
    http: reqwest::Client,
    /// Frames to write on the current connection.
    out: Mutex<Option<mpsc::UnboundedSender<Message>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    /// Our QQ id (0 until known).
    self_id: AtomicI64,
    seen: Mutex<VecDeque<i64>>,
    /// Ids of messages the bot sent (a reply to one addresses the bot).
    bot_msgs: Mutex<VecDeque<i64>>,
    chats: util::InOrder,
}

enum CallError {
    NotConnected,
    /// It was handed over, and the answer never came.
    NoAnswer,
    Failed(String),
}

impl From<CallError> for SendError {
    fn from(e: CallError) -> Self {
        match e {
            CallError::NotConnected => SendError::retry("NapCat is not connected"),
            CallError::NoAnswer => util::unknown("NapCat"),
            CallError::Failed(m) => SendError::fatal(m),
        }
    }
}

impl Napcat {
    fn self_id(&self) -> Option<i64> {
        Some(self.self_id.load(Ordering::Relaxed)).filter(|&i| i != 0)
    }

    async fn call(&self, action: &str, params: Value) -> Result<Value, CallError> {
        self.call_within(ACTION_TIMEOUT, action, params).await
    }

    async fn call_within(&self, time: Duration, action: &str, params: Value) -> Result<Value, CallError> {
        let echo = new_echo();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(echo.clone(), tx);
        let frame = Message::text(json!({ "action": action, "params": params, "echo": echo }).to_string());
        let sent = self.out.lock().unwrap().as_ref().is_some_and(|o| o.send(frame).is_ok());
        if !sent {
            self.pending.lock().unwrap().remove(&echo);
            return Err(CallError::NotConnected);
        }
        let r = tokio::time::timeout(time, rx).await;
        self.pending.lock().unwrap().remove(&echo);
        match r {
            Ok(Ok(resp)) => action_ok(action, &resp).map(|_| resp).map_err(CallError::Failed),
            // (The connection has dropped meanwhile, or the time is over.)
            Ok(Err(_)) | Err(_) => Err(CallError::NoAnswer),
        }
    }

    /// NapCat answers once QQ has the message, with all its files: `bytes` of them.
    async fn send_msg(&self, params: Value, bytes: u64) -> Result<(), SendError> {
        let resp = self.call_within(util::time_for(bytes), "send_msg", params).await?;
        if let Some(mid) = id_num(resp["data"].get("message_id")) {
            push_bounded(&self.bot_msgs, mid);
        }
        Ok(())
    }

    /// One connection: log in, then handle frames until it drops.
    async fn session(self: &Arc<Self>, stop: &mut Stop, attempt: &mut u32) -> Result<(), String> {
        let ws = connect(&self.url, &self.token).await?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        *self.out.lock().unwrap() = Some(tx);
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let me = self.clone();
        let mut login = tokio::spawn(async move { me.call("get_login_info", json!({})).await });
        let mut logged_in = false;
        let mut heartbeat: Option<Duration> = None;
        let result = loop {
            // Three missed heartbeats mean the connection is dead.
            let idle = heartbeat.map(|h| (h * 3).max(Duration::from_secs(15))).unwrap_or(Duration::from_secs(24 * 3600));
            tokio::select! {
                _ = stop.wait() => break Ok(()),
                r = &mut login, if !logged_in => {
                    logged_in = true;
                    match r {
                        Ok(Ok(resp)) => {
                            if let Some(id) = id_num(resp["data"].get("user_id")) {
                                self.self_id.store(id, Ordering::Relaxed);
                            }
                            self.ctx.set_connected(Some(login_detail(&resp["data"])));
                            *attempt = 0;
                        }
                        Ok(Err(CallError::Failed(e))) => break Err(e),
                        _ => break Err("NapCat did not answer get_login_info".into()),
                    }
                }
                f = tokio::time::timeout(idle, stream.next()) => match f {
                    Err(_) => break Err("no heartbeat from NapCat".into()),
                    Ok(None) => break Err("NapCat closed the connection".into()),
                    Ok(Some(Err(e))) => break Err(format!("NapCat connection error: {e}")),
                    Ok(Some(Ok(Message::Text(t)))) => self.dispatch(&t, &mut heartbeat),
                    Ok(Some(Ok(Message::Binary(b)))) => self.dispatch(&String::from_utf8_lossy(&b), &mut heartbeat),
                    Ok(Some(Ok(Message::Close(_)))) => break Err("NapCat closed the connection".into()),
                    Ok(Some(Ok(_))) => {}
                },
            }
        };
        *self.out.lock().unwrap() = None;
        self.pending.lock().unwrap().clear();
        login.abort();
        writer.abort();
        result
    }

    fn dispatch(self: &Arc<Self>, raw: &str, heartbeat: &mut Option<Duration>) {
        let Ok(frame) = serde_json::from_str::<Value>(raw) else { return };
        if !frame.is_object() {
            return;
        }
        if frame.get("post_type").is_none_or(Value::is_null) {
            if let Some(echo) = frame.get("echo").and_then(Value::as_str) {
                if let Some(tx) = self.pending.lock().unwrap().remove(echo) {
                    let _ = tx.send(frame);
                }
            }
            return;
        }
        if let Some(id) = id_num(frame.get("self_id")) {
            self.self_id.store(id, Ordering::Relaxed);
        }
        match frame.get("post_type").and_then(Value::as_str).unwrap_or("") {
            // Each chat gets its messages in the order they come in.
            "message" => {
                let kind = frame.get("message_type").and_then(Value::as_str).unwrap_or("");
                let id = id_str(frame.get(if kind == "group" { "group_id" } else { "user_id" })).unwrap_or_default();
                let (chat, words) = (format!("{kind}:{id}"), parse_segments(&segments(frame.get("message")), self.self_id()).text);
                self.chats.run(&chat, &words, |place| self.clone().on_message(frame, place));
            }
            "notice" => {
                let me = self.clone();
                tokio::spawn(async move { me.on_notice(frame).await });
            }
            "meta_event" if frame.get("meta_event_type").and_then(Value::as_str) == Some("heartbeat") => {
                *heartbeat = frame.get("interval").and_then(Value::as_u64).filter(|&ms| ms > 0).map(Duration::from_millis);
            }
            _ => {}
        }
    }

    async fn on_message(self: Arc<Self>, ev: Value, place: util::Place) {
        if let Some(mid) = ev.get("message_id").and_then(Value::as_i64) {
            if self.seen.lock().unwrap().contains(&mid) {
                return;
            }
            push_bounded(&self.seen, mid);
        }
        let kind = ev.get("message_type").and_then(Value::as_str).unwrap_or("");
        let Some(user) = id_str(ev.get("user_id")) else { return };
        if kind != "group" && kind != "private" {
            return;
        }
        let parsed = parse_segments(&segments(ev.get("message")), self.self_id());
        let sender = ev.get("sender").cloned().unwrap_or(Value::Null);
        let nick = ["card", "nickname"].iter().find_map(|k| sender.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).map(str::to_string);

        // (Who writes in a group core puts in front of his words.)
        let text = parsed.text.clone();
        let chat_id = if kind == "group" {
            let Some(group) = id_str(ev.get("group_id")) else { return };
            let to_bot = parsed.reply_to.is_some_and(|r| self.bot_msgs.lock().unwrap().contains(&r));
            let policy = self.overrides.get(&group).copied().unwrap_or(self.policy);
            if !policy.allows(parsed.mentioned_self || to_bot, random_unit()) {
                return;
            }
            format!("group:{group}")
        } else {
            format!("private:{user}")
        };

        // Nothing of a stranger is fetched. A picture without words is a message of
        // his all the same: core answers it with the pairing code.
        let allowed = self.ctx.is_allowed(&user);
        let mut media = Vec::new();
        if allowed {
            for (url, file, size) in &parsed.images {
                match self.download_image(url, file.as_deref(), *size).await {
                    Ok(p) => media.push(p),
                    Err(e) => eprintln!("napcat: image skipped: {e}"),
                }
            }
        }
        let no_picture = if allowed { media.is_empty() } else { parsed.images.is_empty() };
        if text.is_empty() && no_picture {
            return;
        }
        let msg = Inbound {
            sender_id: user,
            sender_name: nick,
            chat_id,
            text,
            media,
            is_dm: kind == "private",
            meta: json!({ "message_id": ev.get("message_id") }),
            authorized: Some(allowed),
            ..Default::default()
        };
        if allowed && util::calls_off(&self.ctx, &*self, &msg, &place).await || !place.goes_on() {
            return;
        }
        let ch: Arc<dyn Channel> = self.clone();
        self.ctx.receive(ch, msg).await;
    }

    async fn on_notice(self: Arc<Self>, ev: Value) {
        if ev.get("notice_type").and_then(Value::as_str) != Some("group_increase") || !self.welcome {
            return;
        }
        let (Some(group), Some(user)) = (id_num(ev.get("group_id")), id_num(ev.get("user_id"))) else { return };
        if Some(user) == self.self_id() {
            return;
        }
        let name = match self.call("get_group_member_info", json!({ "group_id": group, "user_id": user, "no_cache": true })).await {
            Ok(r) => ["card", "nickname"]
                .iter()
                .find_map(|k| r["data"].get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
                .map(str::to_string)
                .unwrap_or_else(|| user.to_string()),
            Err(_) => user.to_string(),
        };
        // Goes through allowFrom like any message (nanobot: allow the
        // joining user, or "*", for welcomes).
        let msg = Inbound {
            sender_id: user.to_string(),
            chat_id: format!("group:{group}"),
            text: format!("[group event] new member {name} joined group {group}"),
            sender_name: Some(name),
            meta: json!({ "event": "group_increase" }),
            ..Default::default()
        };
        let ch: Arc<dyn Channel> = self.clone();
        self.ctx.receive(ch, msg).await;
    }

    async fn download_image(&self, url: &str, file: Option<&str>, size: Option<u64>) -> Result<std::path::PathBuf, String> {
        if size.is_some_and(|s| s > self.max_image) {
            return Err(format!("{url} is larger than maxImageBytes"));
        }
        punibot_core::tools::web::resolve_url_target(url, false, &[]).await?;
        let resp = self.http.get(url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("{url}: HTTP {}", resp.status().as_u16()));
        }
        let mut data = Vec::new();
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            data.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
            if data.len() as u64 > self.max_image {
                return Err(format!("{url} is larger than maxImageBytes"));
            }
        }
        let name = file.filter(|f| !f.is_empty()).map(str::to_string).unwrap_or_else(|| format!("{}.jpg", chrono::Utc::now().timestamp_millis()));
        save_bytes(&self.ctx.media_dir(), &name, &data)
    }
}

#[async_trait]
impl Channel for Napcat {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut attempt = 0u32;
        loop {
            match self.session(&mut stop, &mut attempt).await {
                Ok(()) => break,
                Err(e) => {
                    eprintln!("napcat: {e}");
                    self.ctx.set_reconnecting(&e);
                }
            }
            if stop.is_set() {
                break;
            }
            // nanobot waits 5 s, 10 s, then 30 s.
            let wait = [5, 10, 30][(attempt as usize).min(2)];
            if !stop.sleep(Duration::from_secs(wait)).await {
                break;
            }
            attempt += 1;
        }
        Ok(())
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let (group, id) = parse_chat(&msg.target.chat_id).ok_or_else(|| SendError::fatal(format!("napcat: invalid chat id '{}'", msg.target.chat_id)))?;
        let mut text = msg.text.trim().to_string();
        for row in &msg.buttons {
            text.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        let mut first: Vec<Value> = Vec::new();
        if group && matches!(msg.kind, OutKind::Answer | OutKind::Command) {
            if let Some(mid) = msg.target.meta.get("message_id").and_then(Value::as_i64) {
                first.push(json!({ "type": "reply", "data": { "id": mid.to_string() } }));
            }
        }
        let has_reply = !first.is_empty();
        let mut parts = util::Parts::new();
        let mut bytes = 0;
        for p in &msg.media {
            match media_segment(p) {
                Ok(seg) => {
                    first.push(seg);
                    bytes += std::fs::metadata(p).map_or(0, |m| m.len());
                }
                Err(e) => parts.leave_out(p, e),
            }
        }
        let chunks = if text.is_empty() { Vec::new() } else { split_message(&text, MAX_TEXT, false) };
        let mut messages: Vec<(Vec<Value>, String)> = Vec::new();
        for (i, chunk) in chunks.into_iter().enumerate() {
            let seg = json!({ "type": "text", "data": { "text": chunk } });
            if i == 0 { first.push(seg) } else { messages.push((vec![seg], chunk)) }
        }
        if first.len() > usize::from(has_reply) {
            let said = first.last().and_then(|s| s["data"]["text"].as_str()).unwrap_or("").to_string();
            messages.insert(0, (first, said));
        }
        for (segs, said) in messages {
            let mut params = json!({ "message": segs });
            if group {
                params["message_type"] = json!("group");
                params["group_id"] = json!(id);
            } else {
                params["message_type"] = json!("private");
                params["user_id"] = json!(id);
            }
            while parts.piece(&said, self.send_msg(params.clone(), bytes).await).await? {}
            // (The files went with the first of them.)
            bytes = 0;
        }
        parts.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cq_codes_and_segments() {
        let segs = segments(Some(&json!("[CQ:reply,id=55][CQ:at,qq=10001] hi &#91;x&#93; [CQ:face,id=14]")));
        assert_eq!(segs.len(), 4);
        let p = parse_segments(&segs, Some(10001));
        assert_eq!(p, Parsed { text: "hi [x] [face:14]".into(), images: vec![], mentioned_self: true, reply_to: Some(55) });

        let arr = json!([
            { "type": "at", "data": { "qq": "999" } },
            { "type": "text", "data": { "text": " hello " } },
            { "type": "image", "data": { "url": "https://x/y.png", "file": "y.png", "file_size": "12" } },
            { "type": "image", "data": { "url": "file:///etc/passwd" } },
        ]);
        let p = parse_segments(&segments(Some(&arr)), Some(10001));
        assert!(!p.mentioned_self);
        assert_eq!(p.text, "@999 hello");
        assert_eq!(p.images, vec![("https://x/y.png".into(), Some("y.png".into()), Some(12))]);
        // Unknown self id: an @ is just text.
        assert!(!parse_segments(&segments(Some(&json!("[CQ:at,qq=10001]"))), None).mentioned_self);
        assert_eq!(segments(Some(&json!("broken [CQ:at"))).len(), 1);
    }

    #[test]
    fn group_policy() {
        assert_eq!(Policy::parse(Some(&json!("open"))), Some(Policy::Open));
        assert_eq!(Policy::parse(Some(&json!(0.25))), Some(Policy::Chance(0.25)));
        assert_eq!(Policy::parse(Some(&json!(2))), None);
        assert!(Policy::Mention.allows(true, 0.9));
        assert!(!Policy::Mention.allows(false, 0.0));
        assert!(Policy::Open.allows(false, 0.9));
        assert!(Policy::Chance(0.5).allows(false, 0.2));
        assert!(!Policy::Chance(0.5).allows(false, 0.7));
        let r = random_unit();
        assert!((0.0..1.0).contains(&r));
    }

    fn driver(root: &Path) -> (Napcat, mpsc::UnboundedReceiver<Message>) {
        let cfg = punibot_core::config::Config::default();
        let state = punibot_core::state::AppState::new(cfg.clone(), punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let (tx, sent) = mpsc::unbounded_channel();
        let nap = Napcat {
            ctx: ChannelContext::new(state, "napcat", Map::new(), &cfg),
            url: String::new(),
            token: String::new(),
            policy: Policy::Mention,
            overrides: HashMap::new(),
            welcome: false,
            max_image: 1,
            http: reqwest::Client::new(),
            out: Mutex::new(Some(tx)),
            pending: Mutex::new(HashMap::new()),
            self_id: AtomicI64::new(1),
            seen: Mutex::new(VecDeque::new()),
            bot_msgs: Mutex::new(VecDeque::new()),
            chats: Default::default(),
        };
        (nap, sent)
    }

    /// NapCat has got a file and never says what became of it: the file is not
    /// handed over a second time, and whoever sent it hears that nobody knows.
    #[tokio::test(start_paused = true)]
    async fn what_was_handed_over_is_not_sent_again() {
        punibot_core::island::set_lang("en");
        let root = std::env::temp_dir().join(format!("napcat-slow-{}", new_echo()));
        std::fs::create_dir_all(&root).unwrap();
        let (nap, mut sent) = driver(&root);
        let file = root.join("report.zip");
        std::fs::File::create(&file).unwrap().set_len(3 << 20).unwrap();
        let mut msg = Outbound::text(punibot_core::channels::Target::new("private:20002"), "Here it is", OutKind::Answer);
        msg.media = vec![file];
        msg.proactive = true;
        let began = tokio::time::Instant::now();
        let e = punibot_core::channels::send_with_retry(&Default::default(), &nap, &msg).await.unwrap_err();
        assert!(!e.retryable && e.message.contains("not known whether it arrived"), "{e}");
        assert_eq!(began.elapsed().as_secs(), 60 + 49, "a file of 3 MB has more than a minute");
        let mut files = 0;
        while let Ok(m) = sent.try_recv() {
            files += usize::from(m.to_string().contains("\"type\":\"file\""));
        }
        assert_eq!(files, 1);
        // Nothing was handed over: that can be tried again.
        *nap.out.lock().unwrap() = None;
        assert!(nap.send(&msg).await.unwrap_err().retryable);
        // A file that cannot be read does not cost the words.
        msg.media = vec![root.join("gone.zip")];
        msg.text.clear();
        let e = nap.send(&msg).await.unwrap_err();
        assert!(e.message.starts_with("Nothing was sent: gone.zip (cannot be read"), "{e}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Nobody knows whether the first piece of a long answer is there: the others
    /// go all the same, and once the line is down it is said which did not.
    #[tokio::test(start_paused = true)]
    async fn a_piece_without_an_answer_holds_no_other_back() {
        punibot_core::island::set_lang("en");
        let root = std::env::temp_dir().join(format!("napcat-long-{}", new_echo()));
        std::fs::create_dir_all(&root).unwrap();
        let (nap, mut sent) = driver(&root);
        let nap = Arc::new(nap);
        let line = nap.clone();
        // Says nothing to the first of each three; the second time it hangs up.
        let napcat = tokio::spawn(async move {
            let mut got = 0;
            while let Some(m) = sent.recv().await {
                let echo = serde_json::from_str::<Value>(m.to_text().unwrap()).unwrap()["echo"].as_str().unwrap().to_string();
                got += 1;
                if got == 4 {
                    *line.out.lock().unwrap() = None;
                    line.pending.lock().unwrap().clear();
                } else if got > 1 {
                    let answer = line.pending.lock().unwrap().remove(&echo).unwrap();
                    let _ = answer.send(json!({ "status": "ok", "retcode": 0, "data": { "message_id": got } }));
                }
            }
            got
        });
        let text = ["ONE", "TWO", "THREE"].map(|n| format!("{}{n}", "word ".repeat(700))).join("\n\n");
        let msg = Outbound::text(punibot_core::channels::Target::new("private:20002"), text, OutKind::Answer);
        let e = nap.send(&msg).await.unwrap_err();
        assert!(!e.retryable && e.message.starts_with("This message went out, but it is not known whether the part that ends with ") && e.message.contains("word ONE\" arrived"), "{e}");
        assert_eq!(nap.bot_msgs.lock().unwrap().len(), 2);

        let e = nap.send(&msg).await.unwrap_err();
        assert!(!e.retryable && e.message.contains("word ONE\": NapCat is not connected. What stands behind that was not sent, and can still be sent."), "{e}");
        assert_eq!(napcat.await.unwrap(), 4);
        let _ = std::fs::remove_dir_all(root);
    }

    /// NapCat takes the next message of PUNI and says so; what stands in it.
    async fn takes(nap: &Napcat, sent: &mut mpsc::UnboundedReceiver<Message>) -> String {
        let m = tokio::time::timeout(Duration::from_secs(10), sent.recv()).await.expect("nothing was sent").unwrap();
        let call: Value = serde_json::from_str(m.to_text().unwrap()).unwrap();
        let answer = nap.pending.lock().unwrap().remove(call["echo"].as_str().unwrap()).unwrap();
        let _ = answer.send(json!({ "status": "ok", "retcode": 0, "data": { "message_id": 1 } }));
        call["params"]["message"].to_string()
    }

    /// A driver that lets 20002 in, and in place of QQ's picture server, which needs
    /// `time` for each of them, a proxy on this PC: nothing goes online.
    async fn with_pictures(root: &Path, time: Duration) -> (Arc<Napcat>, mpsc::UnboundedReceiver<Message>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock.read(&mut [0u8; 4096]).await;
                tokio::time::sleep(time).await;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\npicture").await;
                let _ = sock.shutdown().await;
            }
        });
        let (nap, sent) = driver(root);
        let section = json!({ "allowFrom": ["20002"] }).as_object().unwrap().clone();
        let ctx = ChannelContext::new(nap.ctx.state.clone(), &format!("napcat-{}", new_echo()), section, &Default::default());
        let http = reqwest::Client::builder().proxy(reqwest::Proxy::http(&proxy).unwrap()).build().unwrap();
        (Arc::new(Napcat { ctx, http, policy: Policy::Open, max_image: 1000, ..nap }), sent)
    }

    /// What comes right behind a picture waits until that is there. `/stop` does not:
    /// neither the picture nor what stands behind it goes on. (All of these are
    /// commands, so that no model is asked.)
    #[tokio::test]
    async fn nothing_overtakes_a_picture_but_a_stop() {
        punibot_core::island::set_lang("en");
        let root = std::env::temp_dir().join(format!("napcat-order-{}", new_echo()));
        std::fs::create_dir_all(&root).unwrap();
        let (nap, mut sent) = with_pictures(&root, Duration::from_millis(400)).await;
        let says = |id: i64, words: &str, picture: bool| {
            let mut message = vec![json!({ "type": "text", "data": { "text": words } })];
            if picture {
                message.push(json!({ "type": "image", "data": { "url": "http://93.184.216.34/p.png", "file": "p.png" } }));
            }
            let event = json!({ "post_type": "message", "message_type": "private", "message_id": id, "user_id": 20002, "self_id": 1, "message": message });
            nap.dispatch(&event.to_string(), &mut None);
        };
        says(1, "/goal", true);
        says(2, "/help", false);
        for reply in ["Usage: /goal", "/cancel_goal"] {
            let said = takes(&nap, &mut sent).await;
            assert!(said.contains(reply), "{reply}: {said}");
        }
        says(3, "/goal", true);
        says(4, "/help", false);
        says(5, "/stop", false);
        let said = takes(&nap, &mut sent).await;
        assert!(said.contains("Stopped. Messages sent earlier"), "{said}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(sent.try_recv().is_err(), "the picture or what stood behind it went on");
        says(6, "/help", false);
        assert!(takes(&nap, &mut sent).await.contains("/cancel_goal"));
        let _ = std::fs::remove_dir_all(nap.ctx.media_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Somebody who is not let in leaves no picture on this PC, neither in a group
    /// nor in private, where he gets his code all the same. Whoever is let in is
    /// understood as before.
    #[tokio::test]
    async fn pictures_of_strangers_are_not_fetched() {
        let root = std::env::temp_dir().join(format!("napcat-strangers-{}", new_echo()));
        std::fs::create_dir_all(&root).unwrap();
        let (nap, mut sent) = with_pictures(&root, Duration::ZERO).await;
        let folder = nap.ctx.media_dir();
        let message = |id: i64, kind: &str, user: i64, text: &str| {
            let picture = json!({ "type": "image", "data": { "url": "http://93.184.216.34/p.png", "file": "p.png" } });
            json!({ "message_type": kind, "message_id": id, "group_id": 555, "user_id": user, "message": [{ "type": "text", "data": { "text": text } }, picture] })
        };
        let kept = || -> Vec<Vec<u8>> { std::fs::read_dir(&folder).unwrap().flatten().map(|f| std::fs::read(f.path()).unwrap()).collect() };

        let alone = util::Place::alone;
        nap.clone().on_message(message(1, "group", 30003, "look"), alone()).await;
        assert!(sent.try_recv().is_err(), "a group hears nothing of it");
        let (_, said) = tokio::join!(nap.clone().on_message(message(2, "private", 30003, ""), alone()), takes(&nap, &mut sent));
        assert!(said.contains("pairing code"), "{said}");
        assert!(kept().is_empty(), "{:?}", kept());

        // (A command, so that no model is asked.)
        let (_, said) = tokio::join!(nap.clone().on_message(message(3, "private", 20002, "/help"), alone()), takes(&nap, &mut sent));
        assert!(said.contains("/stop"), "{said}");
        assert_eq!(kept(), vec![b"picture".to_vec()]);
        let _ = std::fs::remove_dir_all(folder);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn chats_and_segments() {
        assert_eq!(parse_chat("group:123"), Some((true, 123)));
        assert_eq!(parse_chat("private:7"), Some((false, 7)));
        assert_eq!(parse_chat("7"), None);
        assert_eq!(parse_chat("group:abc"), None);
        let dir = std::env::temp_dir().join(format!("napcat-seg-{}", new_echo()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("a.png");
        std::fs::write(&img, b"png").unwrap();
        assert_eq!(media_segment(&img).unwrap(), json!({ "type": "image", "data": { "file": "base64://cG5n" } }));
        let doc = dir.join("a.txt");
        std::fs::write(&doc, b"png").unwrap();
        assert_eq!(media_segment(&doc).unwrap()["type"], "file");
        assert!(media_segment(&dir.join("missing.png")).is_err());
        let _ = std::fs::remove_dir_all(dir);
        assert!(action_ok("x", &json!({ "status": "ok", "retcode": 0 })).is_ok());
        assert!(action_ok("x", &json!({ "status": "failed", "retcode": 100 })).is_err());
        assert_eq!(login_detail(&json!({ "nickname": "puni", "user_id": 10001 })), "QQ puni (10001)");
    }
}
