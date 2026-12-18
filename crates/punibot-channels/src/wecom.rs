//! WeCom (WeChat Work) AI bot over the long connection: one WebSocket to
//! `openws.work.weixin.qq.com` carries everything. Ported from nanobot's
//! `channels/wecom/runtime.py`, which uses `wecom_aibot_sdk.WSClient`; the
//! protocol is done by hand here:
//!
//! - every frame is `{"cmd", "headers": {"req_id"}, "body"}`; answers to our
//!   commands come back without `cmd` and with the same `req_id`,
//! - `aibot_subscribe` (bot id + secret) authenticates, `ping` every 30 s,
//! - `aibot_msg_callback` / `aibot_event_callback` bring messages and events,
//! - `aibot_respond_msg` (with the message's `req_id`) replies, as a stream
//!   that is updated in place (`stream.id`, `finish`), so answers stream,
//! - `aibot_send_msg` sends on our own initiative (cron, `message` tool),
//! - `aibot_respond_welcome_msg` answers `enter_chat` with `welcomeMessage`,
//! - attachments are uploaded in chunks (`aibot_upload_media_*`); received
//!   files are AES-256-CBC encrypted with the message's `aeskey`.
//!
//! Hidden settings: `wsUrl` (tests), `streaming` (default on).

use crate::ws;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop, Target};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::util;

const WS_URL: &str = "wss://openws.work.weixin.qq.com";
const HEARTBEAT: Duration = Duration::from_secs(30);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;
/// A stream's content is limited to 20480 bytes: at most 3 bytes a character.
const MAX_STREAM_CHARS: usize = 6000;
const UPLOAD_CHUNK: usize = 512 * 1024;
const SEEN_MAX: usize = 1000;

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "wecom"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(WeCom::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        let bot = WeCom::new(ctx.clone(), cfg);
        match bot.open().await {
            Ok(mut socket) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                Ok(format!("bot {}", bot.cfg.bot_id))
            }
            Err(End::Fatal(e)) => Err(e),
            Err(End::Retry(e)) => Err(format!("Could not reach WeCom now, try again later ({e}).")),
            Err(End::Stopped) => Err("cancelled".into()),
        }
    }
}

#[derive(Debug, Clone)]
struct Settings {
    bot_id: String,
    secret: String,
    ws_url: String,
    welcome: String,
    streaming: bool,
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let (bot_id, secret) = (ctx.str("botId"), ctx.str("secret"));
        if bot_id.is_empty() || secret.is_empty() {
            return Err("The WeCom Bot ID and Secret are required.".into());
        }
        Ok(Self { bot_id, secret, ws_url: ctx.str_or("wsUrl", WS_URL), welcome: ctx.str_raw("welcomeMessage").trim().to_string(), streaming: ctx.bool("streaming", true) })
    }
}

pub struct WeCom {
    ctx: ChannelContext,
    cfg: Settings,
    /// Frames to write on the current connection.
    link: Mutex<Option<mpsc::UnboundedSender<String>>>,
    /// Waiting for answers, by req_id (replies to one message share it and
    /// are answered in order).
    pending: Mutex<HashMap<String, VecDeque<oneshot::Sender<Value>>>>,
    seen: Mutex<VecDeque<String>>,
    /// Streams being shown: relay stream id → (WeCom stream id, last text).
    streams: Mutex<HashMap<String, (String, String)>>,
}

enum End {
    Stopped,
    Fatal(String),
    Retry(String),
}

/// A command frame.
fn frame(cmd: &str, req_id: &str, body: Option<Value>) -> Value {
    let mut f = json!({ "cmd": cmd, "headers": { "req_id": req_id } });
    if let Some(b) = body {
        f["body"] = b;
    }
    f
}

fn new_req_id(prefix: &str) -> String {
    format!("{prefix}_{}_{}", chrono::Utc::now().timestamp_millis(), &uuid::Uuid::new_v4().simple().to_string()[..8])
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> &'a str {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or("")
}

async fn next_json(socket: &mut ws::Ws) -> Result<Value, String> {
    loop {
        match socket.next().await {
            None => return Err("WeCom closed the connection".into()),
            Some(Err(e)) => return Err(format!("WeCom connection failed: {e}")),
            Some(Ok(Message::Text(t))) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    return Ok(v);
                }
            }
            Some(Ok(Message::Close(f))) => return Err(format!("WeCom closed the connection ({})", f.map(|f| f.reason.to_string()).unwrap_or_default())),
            Some(Ok(_)) => {}
        }
    }
}

impl WeCom {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        Self { ctx, cfg, link: Mutex::default(), pending: Mutex::default(), seen: Mutex::default(), streams: Mutex::default() }
    }

    /// Connect and subscribe.
    async fn open(&self) -> Result<ws::Ws, End> {
        let proxy = self.ctx.proxy_url();
        let mut socket = ws::connect(&self.cfg.ws_url, proxy.as_deref(), Duration::from_secs(30))
            .await
            .map_err(|e| End::Retry(format!("cannot connect to WeCom: {e}")))?;
        let rid = new_req_id("aibot_subscribe");
        let sub = frame("aibot_subscribe", &rid, Some(json!({ "bot_id": self.cfg.bot_id, "secret": self.cfg.secret })));
        socket.send(Message::Text(sub.to_string().into())).await.map_err(|e| End::Retry(format!("WeCom: {e}")))?;
        let answer = async {
            loop {
                let f = next_json(&mut socket).await?;
                if f.get("cmd").is_none() && str_at(&f, "/headers/req_id") == rid {
                    return Ok::<Value, String>(f);
                }
            }
        };
        let answer = match tokio::time::timeout(ANSWER_TIMEOUT, answer).await {
            Ok(Ok(f)) => f,
            Ok(Err(e)) => return Err(End::Retry(e)),
            Err(_) => return Err(End::Retry("WeCom did not answer the subscription".into())),
        };
        subscribe_result(&answer)?;
        Ok(socket)
    }

    async fn connection(self: &Arc<Self>, stop: &mut Stop, connected: &mut bool) -> End {
        let mut socket = tokio::select! {
            r = self.open() => match r {
                Ok(s) => s,
                Err(e) => return e,
            },
            _ = stop.wait() => return End::Stopped,
        };
        self.ctx.set_connected(Some(format!("bot {}", self.cfg.bot_id)));
        *connected = true;
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        *self.link.lock().unwrap() = Some(tx);
        let end = self.pump(&mut socket, &mut rx, stop).await;
        *self.link.lock().unwrap() = None;
        self.pending.lock().unwrap().clear();
        end
    }

    async fn pump(self: &Arc<Self>, socket: &mut ws::Ws, rx: &mut mpsc::UnboundedReceiver<String>, stop: &mut Stop) -> End {
        let mut next_ping = Instant::now() + HEARTBEAT;
        let mut unanswered = 0u32;
        loop {
            tokio::select! {
                _ = stop.wait() => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                    return End::Stopped;
                }
                Some(out) = rx.recv() => {
                    if let Err(e) = socket.send(Message::Text(out.into())).await {
                        return End::Retry(format!("WeCom: {e}"));
                    }
                }
                _ = tokio::time::sleep_until(next_ping) => {
                    if unanswered >= 2 {
                        return End::Retry("no heartbeat answer from WeCom".into());
                    }
                    unanswered += 1;
                    next_ping = Instant::now() + HEARTBEAT;
                    if let Err(e) = socket.send(Message::Text(frame("ping", &new_req_id("ping"), None).to_string().into())).await {
                        return End::Retry(format!("WeCom: {e}"));
                    }
                }
                f = next_json(socket) => {
                    let f = match f {
                        Ok(f) => f,
                        Err(e) => return End::Retry(e),
                    };
                    match f.get("cmd").and_then(Value::as_str) {
                        Some("aibot_msg_callback") => {
                            tokio::spawn(self.clone().on_message(f));
                        }
                        Some("aibot_event_callback") => {
                            if str_at(&f, "/body/event/eventtype") == "disconnected_event" {
                                return End::Retry("WeCom moved the bot to another connection (is punibot running twice with this bot?)".into());
                            }
                            tokio::spawn(self.clone().on_event(f));
                        }
                        Some(_) => {}
                        None => {
                            let rid = str_at(&f, "/headers/req_id").to_string();
                            if rid.starts_with("ping") {
                                unanswered = 0;
                            } else {
                                self.resolve(&rid, f);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Hand an answer to whoever waits for it.
    fn resolve(&self, rid: &str, answer: Value) {
        let mut pending = self.pending.lock().unwrap();
        let Some(queue) = pending.get_mut(rid) else { return };
        let mut answer = Some(answer);
        while let Some(tx) = queue.pop_front() {
            match tx.send(answer.take().unwrap_or(Value::Null)) {
                Ok(()) => break,
                Err(back) => answer = Some(back), // the waiter gave up
            }
        }
        if queue.is_empty() {
            pending.remove(rid);
        }
    }

    /// Send a command and wait for its answer.
    async fn request(&self, cmd: &str, rid: &str, body: Value) -> Result<Value, SendError> {
        let link = self.link.lock().unwrap().clone().ok_or_else(|| SendError::retry("WeCom is not connected"))?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().entry(rid.to_string()).or_default().push_back(tx);
        if link.send(frame(cmd, rid, Some(body)).to_string()).is_err() {
            return Err(SendError::retry("WeCom is not connected"));
        }
        let answer = match tokio::time::timeout(ANSWER_TIMEOUT, rx).await {
            Ok(Ok(a)) => a,
            Ok(Err(_)) => return Err(SendError::retry("the WeCom connection dropped")),
            Err(_) => return Err(SendError::retry(format!("WeCom did not answer {cmd}"))),
        };
        match answer.get("errcode").and_then(Value::as_i64).unwrap_or(0) {
            0 => Ok(answer),
            code => {
                let message = format!("WeCom {cmd}: errcode {code} {}", str_at(&answer, "/errmsg"));
                Err(SendError { message, retryable: matches!(code, -1 | 45009), retry_after: None })
            }
        }
    }

    async fn reply_stream(&self, req_id: &str, stream_id: &str, content: &str, finish: bool) -> Result<(), SendError> {
        let body = json!({ "msgtype": "stream", "stream": { "id": stream_id, "finish": finish, "content": content } });
        self.request("aibot_respond_msg", req_id, body).await.map(|_| ())
    }

    /// Send on our own initiative (no message to reply to).
    async fn send_msg(&self, chat_id: &str, mut body: Value) -> Result<(), SendError> {
        body["chatid"] = json!(chat_id);
        self.request("aibot_send_msg", &new_req_id("aibot_send_msg"), body).await.map(|_| ())
    }

    async fn on_message(self: Arc<Self>, f: Value) {
        let req_id = str_at(&f, "/headers/req_id").to_string();
        let Some(m) = f.get("body").and_then(parse_message) else { return };
        let meta = json!({ "req_id": req_id, "chattype": m.chat_type });
        let ch: Arc<dyn Channel> = self.clone();
        if !self.ctx.is_allowed(&m.sender) {
            // Strangers in a 1:1 chat get a pairing code; in groups they are ignored.
            if m.chat_type != "group" {
                let msg = Inbound { sender_id: m.sender, chat_id: m.chat_id, is_dm: true, meta, authorized: Some(false), ..Default::default() };
                self.ctx.receive(ch, msg).await;
            }
            return;
        }
        {
            let mut seen = self.seen.lock().unwrap();
            if seen.contains(&m.msg_id) {
                return;
            }
            seen.push_back(m.msg_id.clone());
            while seen.len() > SEEN_MAX {
                seen.pop_front();
            }
        }
        let mut lines = Vec::new();
        let mut media = Vec::new();
        for part in m.parts {
            match part {
                Part::Text(t) => lines.push(t),
                Part::Media { url, aes_key, kind, name, failed } => match self.download(&url, &aes_key, kind, name.as_deref()).await {
                    Ok(p) => {
                        let shown = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        lines.push(format!("[{kind}: {shown}]"));
                        media.push(p);
                    }
                    Err(e) => {
                        eprintln!("wecom: media download failed: {e}");
                        lines.extend(failed);
                    }
                },
            }
        }
        let text = lines.join("\n");
        if text.is_empty() {
            return;
        }
        let msg = Inbound {
            sender_id: m.sender,
            chat_id: m.chat_id,
            text,
            media,
            is_dm: m.chat_type != "group",
            meta,
            authorized: Some(true),
            ..Default::default()
        };
        self.ctx.receive(ch, msg).await;
    }

    async fn on_event(self: Arc<Self>, f: Value) {
        if str_at(&f, "/body/event/eventtype") != "enter_chat" || self.cfg.welcome.is_empty() {
            return;
        }
        let chat = Some(str_at(&f, "/body/chatid")).filter(|s| !s.is_empty()).unwrap_or(str_at(&f, "/body/from/userid"));
        if chat.is_empty() || !self.ctx.is_allowed(chat) {
            return;
        }
        let body = json!({ "msgtype": "text", "text": { "content": self.cfg.welcome } });
        if let Err(e) = self.request("aibot_respond_welcome_msg", str_at(&f, "/headers/req_id"), body).await {
            eprintln!("wecom: welcome message failed: {e}");
        }
    }

    /// Download and decrypt a received file into the media folder.
    async fn download(&self, url: &str, aes_key: &str, kind: &str, name: Option<&str>) -> Result<PathBuf, String> {
        let resp = self.ctx.http.get(url).timeout(Duration::from_secs(120)).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let header_name = resp.headers().get("content-disposition").and_then(|v| v.to_str().ok()).and_then(disposition_name);
        if resp.content_length().is_some_and(|n| n > MAX_DOWNLOAD) {
            return Err("file too large".into());
        }
        let mut data = Vec::new();
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            data.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
            if data.len() as u64 > MAX_DOWNLOAD {
                return Err("file too large".into());
            }
        }
        let plain = decrypt_media(&data, aes_key)?;
        let fallback = format!("{kind}_{}", chrono::Utc::now().timestamp_millis());
        let name = name.map(str::to_string).or(header_name).unwrap_or(fallback);
        let name = Path::new(&name).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| kind.to_string());
        util::save_bytes(&self.ctx.media_dir(), &name, &plain)
    }

    /// Upload a file in chunks; returns (media type, media id).
    async fn upload(&self, path: &Path) -> Result<(String, String), SendError> {
        let data = std::fs::read(path).map_err(|e| SendError::fatal(format!("cannot read {}: {e}", path.display())))?;
        if data.is_empty() {
            return Err(SendError::fatal("empty file"));
        }
        let kind = media_kind(path);
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let chunks: Vec<&[u8]> = data.chunks(UPLOAD_CHUNK).collect();
        let init = json!({ "type": kind, "filename": name, "total_size": data.len(), "total_chunks": chunks.len(), "md5": md5_hex(&data) });
        let answer = self.request("aibot_upload_media_init", &new_req_id("aibot_upload_media_init"), init).await?;
        let upload_id = str_at(&answer, "/body/upload_id").to_string();
        if upload_id.is_empty() {
            return Err(SendError::fatal("WeCom returned no upload id"));
        }
        let b64 = base64::engine::general_purpose::STANDARD;
        for (i, c) in chunks.iter().enumerate() {
            let body = json!({ "upload_id": upload_id, "chunk_index": i, "base64_data": b64.encode(c) });
            self.request("aibot_upload_media_chunk", &new_req_id("aibot_upload_media_chunk"), body).await?;
        }
        let done = self.request("aibot_upload_media_finish", &new_req_id("aibot_upload_media_finish"), json!({ "upload_id": upload_id })).await?;
        let media_id = str_at(&done, "/body/media_id").to_string();
        if media_id.is_empty() {
            return Err(SendError::fatal("WeCom returned no media id"));
        }
        let kind = Some(str_at(&done, "/body/type")).filter(|t| !t.is_empty()).unwrap_or(kind);
        Ok((kind.to_string(), media_id))
    }
}

#[async_trait]
impl Channel for WeCom {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut failures = 0u32;
        loop {
            let mut connected = false;
            let end = self.connection(&mut stop, &mut connected).await;
            if connected {
                failures = 0;
            }
            match end {
                End::Stopped => return Ok(()),
                End::Fatal(e) => return Err(e),
                End::Retry(e) => {
                    eprintln!("wecom: {e}; reconnecting");
                    self.ctx.set_reconnecting(&e);
                    if !stop.sleep(util::backoff(failures)).await {
                        return Ok(());
                    }
                    failures += 1;
                }
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let chat_id = msg.target.chat_id.as_str();
        // Reply to the message when there is one, else send proactively.
        let req_id = msg.target.meta_str("req_id").filter(|_| !msg.proactive);
        let mut text = msg.text.trim().to_string();
        for row in &msg.buttons {
            text.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        for p in &msg.media {
            if !p.is_file() {
                eprintln!("wecom: media file not found: {}", p.display());
                continue;
            }
            let (kind, media_id) = match self.upload(p).await {
                Ok(u) => u,
                Err(e) => {
                    eprintln!("wecom: media upload failed for {}: {e}", p.display());
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    text.push_str(&format!("\n[file upload failed: {name}]"));
                    continue;
                }
            };
            let body = json!({ "msgtype": kind, kind.as_str(): { "media_id": media_id } });
            match req_id {
                Some(r) => self.request("aibot_respond_msg", r, body).await.map(|_| ())?,
                None => self.send_msg(chat_id, body).await?,
            }
        }
        let text = text.trim();
        if text.is_empty() {
            return Ok(());
        }
        for part in split_message(text, MAX_STREAM_CHARS, false) {
            match req_id {
                Some(r) => self.reply_stream(r, &new_req_id("stream"), &part, true).await?,
                None => self.send_msg(chat_id, json!({ "msgtype": "markdown", "markdown": { "content": part } })).await?,
            }
        }
        Ok(())
    }

    fn streaming(&self) -> bool {
        self.cfg.streaming
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let Some(req_id) = target.meta_str("req_id") else {
            if done {
                let mut out = Outbound::text(target.clone(), text, OutKind::Answer);
                out.proactive = true;
                return self.send(&out).await;
            }
            return Ok(());
        };
        if !done {
            let shown: String = text.chars().take(MAX_STREAM_CHARS).collect();
            let id = {
                let mut streams = self.streams.lock().unwrap();
                let entry = streams.entry(stream_id.to_string()).or_insert_with(|| (new_req_id("stream"), String::new()));
                entry.1 = shown.clone();
                entry.0.clone()
            };
            return self.reply_stream(req_id, &id, &shown, false).await;
        }
        let id = self.streams.lock().unwrap().remove(stream_id).map(|s| s.0).unwrap_or_else(|| new_req_id("stream"));
        for (i, part) in split_message(text, MAX_STREAM_CHARS, false).iter().enumerate() {
            let sid = if i == 0 { id.clone() } else { new_req_id("stream") };
            self.reply_stream(req_id, &sid, part, true).await?;
        }
        Ok(())
    }

    async fn stream_discard(&self, target: &Target, stream_id: &str) {
        // A stream cannot be removed: close it with what it shows.
        let Some((id, shown)) = self.streams.lock().unwrap().remove(stream_id) else { return };
        if let Some(req_id) = target.meta_str("req_id") {
            let _ = self.reply_stream(req_id, &id, &shown, true).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Protocol helpers

fn subscribe_result(answer: &Value) -> Result<(), End> {
    match answer.get("errcode").and_then(Value::as_i64).unwrap_or(0) {
        0 => Ok(()),
        -1 => Err(End::Retry("WeCom is busy (errcode -1)".into())),
        code => Err(End::Fatal(format!("WeCom rejected the Bot ID / Secret (errcode {code}: {}).", str_at(answer, "/errmsg")))),
    }
}

#[derive(Debug, PartialEq)]
enum Part {
    Text(String),
    /// A file to download; `failed` is shown when that fails.
    Media { url: String, aes_key: String, kind: &'static str, name: Option<String>, failed: Option<String> },
}

#[derive(Debug, PartialEq)]
struct Received {
    msg_id: String,
    sender: String,
    chat_id: String,
    chat_type: String,
    parts: Vec<Part>,
}

fn placeholder(kind: &str) -> String {
    match kind {
        "image" => "[image]".into(),
        "voice" => "[voice]".into(),
        "file" => "[file]".into(),
        "mixed" => "[mixed content]".into(),
        other => format!("[{other}]"),
    }
}

fn media_part(v: &Value, kind: &'static str, failed: Option<String>) -> Option<Part> {
    let (url, key) = (str_at(v, "/url"), str_at(v, "/aeskey"));
    if url.is_empty() || key.is_empty() {
        return failed.map(Part::Text);
    }
    let name = Some(str_at(v, "/name").to_string()).filter(|n| !n.is_empty());
    Some(Part::Media { url: url.into(), aes_key: key.into(), kind, name, failed })
}

/// Read a message callback body as nanobot does.
fn parse_message(body: &Value) -> Option<Received> {
    if !body.is_object() {
        return None;
    }
    let sender = Some(str_at(body, "/from/userid")).filter(|s| !s.is_empty()).unwrap_or("unknown").to_string();
    let mut msg_id = str_at(body, "/msgid").to_string();
    if msg_id.is_empty() {
        msg_id = format!("{}_{}", str_at(body, "/chatid"), body.get("sendertime").map(|v| v.to_string()).unwrap_or_default());
    }
    let chat_type = Some(str_at(body, "/chattype")).filter(|s| !s.is_empty()).unwrap_or("single").to_string();
    let chat_id = Some(str_at(body, "/chatid")).filter(|s| !s.is_empty()).unwrap_or(&sender).to_string();
    let kind = str_at(body, "/msgtype");
    let mut parts = Vec::new();
    let text = |v: &Value| Some(str_at(v, "/text/content").to_string()).filter(|t| !t.is_empty()).map(Part::Text);
    match kind {
        "text" => parts.extend(text(body)),
        "image" => parts.extend(media_part(&body["image"], "image", Some("[image: download failed]".into()))),
        "voice" => {
            let t = str_at(body, "/voice/content");
            parts.push(Part::Text(if t.is_empty() { "[voice]".into() } else { format!("[voice] {t}") }));
        }
        "file" => {
            let name = Some(str_at(body, "/file/name")).filter(|n| !n.is_empty()).unwrap_or("unknown");
            parts.extend(media_part(&body["file"], "file", Some(format!("[file: {name}: download failed]"))));
        }
        "mixed" => {
            for item in body.pointer("/mixed/msg_item").and_then(Value::as_array).into_iter().flatten() {
                match str_at(item, "/msgtype") {
                    "text" => parts.extend(text(item)),
                    "image" => parts.extend(media_part(&item["image"], "image", None)),
                    other => parts.push(Part::Text(placeholder(other))),
                }
            }
        }
        other => parts.push(Part::Text(placeholder(other))),
    }
    Some(Received { msg_id, sender, chat_id, chat_type, parts })
}

/// The WeCom media type for an upload.
fn media_kind(path: &Path) -> &'static str {
    match path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp") => "image",
        Some("amr") => "voice",
        Some("mp4") => "video",
        _ => "file",
    }
}

/// The file name in a `Content-Disposition` header.
fn disposition_name(header: &str) -> Option<String> {
    let decode = |v: &str| urlencoding::decode(v).map(|c| c.into_owned()).unwrap_or_else(|_| v.to_string());
    let params: Vec<&str> = header.split(';').map(str::trim).collect();
    if let Some(v) = params.iter().find_map(|p| p.strip_prefix("filename*=")) {
        let v = v.trim_matches('"');
        return Some(decode(v.split_once("''").map(|(_, r)| r).unwrap_or(v))).filter(|n| !n.is_empty());
    }
    params.iter().find_map(|p| p.strip_prefix("filename=")).map(|v| decode(v.trim_matches('"'))).filter(|n| !n.is_empty())
}

/// Decrypt a received file: AES-256-CBC, key = base64(aeskey), IV = the
/// first 16 key bytes, PKCS#7 padding up to 32 bytes.
fn decrypt_media(data: &[u8], aes_key: &str) -> Result<Vec<u8>, String> {
    use aes::cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit};
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent).with_decode_allow_trailing_bits(true),
    );
    let key = engine.decode(aes_key.trim()).map_err(|e| format!("bad aeskey: {e}"))?;
    let cipher = aes::Aes256::new_from_slice(&key).map_err(|_| "bad aeskey length".to_string())?;
    if data.is_empty() || !data.len().is_multiple_of(16) {
        return Err("encrypted data has a bad length".into());
    }
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&key[..16]);
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        out.extend(block.iter().zip(prev.iter()).map(|(b, p)| b ^ p));
        prev.copy_from_slice(chunk);
    }
    let pad = *out.last().unwrap_or(&0) as usize;
    if pad == 0 || pad > 32 || pad > out.len() {
        return Err("bad padding (wrong aeskey?)".into());
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// MD5 as lowercase hex (the upload init asks for it).
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32).collect();
    let mut h: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut tail = data[data.len() - data.len() % 64..].to_vec();
    tail.push(0x80);
    while tail.len() % 64 != 56 {
        tail.push(0);
    }
    tail.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_le_bytes());
    for block in data[..data.len() - data.len() % 64].chunks_exact(64).chain(tail.chunks_exact(64)) {
        let m: Vec<u32> = block.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[(i / 16) * 4 + i % 4]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().flat_map(|x| x.to_le_bytes()).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encrypt(plain: &[u8], key: &[u8; 32]) -> Vec<u8> {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let pad = 32 - plain.len() % 32;
        let mut data = plain.to_vec();
        data.extend(vec![pad as u8; pad]);
        let cipher = aes::Aes256::new_from_slice(key).unwrap();
        let mut prev: [u8; 16] = key[..16].try_into().unwrap();
        let mut out = Vec::new();
        for chunk in data.chunks_exact(16) {
            let mixed: Vec<u8> = chunk.iter().zip(prev.iter()).map(|(a, b)| a ^ b).collect();
            let mut block = GenericArray::clone_from_slice(&mixed);
            cipher.encrypt_block(&mut block);
            prev.copy_from_slice(&block);
            out.extend_from_slice(&block);
        }
        out
    }

    #[test]
    fn media_decrypts() {
        let key = [7u8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(key);
        let data = encrypt(b"hello wecom", &key);
        assert_eq!(decrypt_media(&data, &b64).unwrap(), b"hello wecom");
        // Without the padding character, as WeCom often sends it.
        assert_eq!(decrypt_media(&data, b64.trim_end_matches('=')).unwrap(), b"hello wecom");
        assert!(decrypt_media(&data, &base64::engine::general_purpose::STANDARD.encode([8u8; 32])).is_err());
        assert!(decrypt_media(&data[..5], &b64).is_err());
        assert!(decrypt_media(&data, "short").is_err());
    }

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b"The quick brown fox jumps over the lazy dog"), "9e107d9d372bb6826bd81d3542a419d6");
        let digits = "1234567890".repeat(8);
        assert_eq!(md5_hex(digits.as_bytes()), "57edf4a22be3c955ac49da2e2107b67a");
    }

    #[test]
    fn messages_parse() {
        let m = parse_message(&json!({
            "msgid": "m1", "chatid": "g1", "chattype": "group", "from": { "userid": "alice" },
            "msgtype": "text", "text": { "content": "hi" },
        }))
        .unwrap();
        assert_eq!(m, Received { msg_id: "m1".into(), sender: "alice".into(), chat_id: "g1".into(), chat_type: "group".into(), parts: vec![Part::Text("hi".into())] });

        let single = parse_message(&json!({ "from": { "userid": "bob" }, "msgtype": "voice", "voice": { "content": "spoken" }, "sendertime": 5 })).unwrap();
        assert_eq!((single.chat_id.as_str(), single.chat_type.as_str(), single.msg_id.as_str()), ("bob", "single", "_5"));
        assert_eq!(single.parts, vec![Part::Text("[voice] spoken".into())]);

        let file = parse_message(&json!({ "msgtype": "file", "file": { "url": "https://x/f", "aeskey": "k", "name": "a.pdf" } })).unwrap();
        assert!(matches!(&file.parts[0], Part::Media { kind: "file", name: Some(n), .. } if n == "a.pdf"));
        let broken = parse_message(&json!({ "msgtype": "image", "image": {} })).unwrap();
        assert_eq!(broken.parts, vec![Part::Text("[image: download failed]".into())]);

        let mixed = parse_message(&json!({ "msgtype": "mixed", "mixed": { "msg_item": [
            { "msgtype": "text", "text": { "content": "look" } },
            { "msgtype": "image", "image": { "url": "https://x/i", "aeskey": "k" } },
            { "msgtype": "file" },
        ] } }))
        .unwrap();
        assert_eq!(mixed.parts.len(), 3);
        assert_eq!(mixed.parts[2], Part::Text("[file]".into()));
        assert_eq!(parse_message(&json!({ "msgtype": "video" })).unwrap().parts, vec![Part::Text("[video]".into())]);
        assert!(parse_message(&json!("x")).is_none());
    }

    #[test]
    fn helpers() {
        assert_eq!(disposition_name("attachment; filename=\"a b.pdf\""), Some("a b.pdf".into()));
        assert_eq!(disposition_name("attachment; filename*=UTF-8''%E6%96%87%E4%BB%B6.txt"), Some("文件.txt".into()));
        assert_eq!(disposition_name("inline"), None);
        assert_eq!(media_kind(Path::new("x.PNG")), "image");
        assert_eq!(media_kind(Path::new("x.pdf")), "file");
        assert!(subscribe_result(&json!({ "errcode": 0 })).is_ok());
        assert!(matches!(subscribe_result(&json!({ "errcode": 40001, "errmsg": "invalid secret" })), Err(End::Fatal(e)) if e.contains("40001")));
        assert!(matches!(subscribe_result(&json!({ "errcode": -1 })), Err(End::Retry(_))));
        assert_eq!(frame("ping", "r", None), json!({ "cmd": "ping", "headers": { "req_id": "r" } }));
    }
}
