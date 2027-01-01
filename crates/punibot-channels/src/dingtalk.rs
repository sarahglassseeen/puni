//! DingTalk: Stream Mode (a WebSocket opened with a ticket from
//! `/v1.0/gateway/connections/open`) brings bot messages in; the robot
//! OpenAPI (`oToMessages/batchSend`, `groupMessages/send`) sends replies.
//! Ported from nanobot's `channels/dingtalk/runtime.py`, which uses the
//! `dingtalk-stream` SDK; the stream protocol is done by hand here.
//!
//! Chats: a DM is the sender's staff id, a group is `group:<conversationId>`
//! (with `groupUserIsolation` each member gets their own session). DingTalk
//! only delivers group messages that @mention the bot.
//!
//! Hidden settings (for tests): `apiBase` (api.dingtalk.com), `oapiBase`
//! (oapi.dingtalk.com, media upload).

use crate::ws;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop, Target};
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::util;

const API_BASE: &str = "https://api.dingtalk.com";
const OAPI_BASE: &str = "https://oapi.dingtalk.com";
const BOT_TOPIC: &str = "/v1.0/im/bot/messages/get";
const MAX_TEXT: usize = 5000;
const MAX_REMOTE_MEDIA: u64 = 20 * 1024 * 1024;
const MAX_INBOUND_FILE: u64 = 200 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const SENDER_NAME_MAX: usize = 80;
const PING_INTERVAL: Duration = Duration::from_secs(30);
const PRIVATE_CHAT_DISABLED: &str = "该机器人未开启私聊，请在群聊中与我对话。";

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "dingtalk"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        Ok(Arc::new(DingTalk::new(ctx, cfg)))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        let bot = DingTalk::new(ctx.clone(), cfg);
        match bot.token().await {
            Ok(_) => Ok(format!("app {}", bot.cfg.client_id)),
            Err(e) if e.retryable => Err(format!("Could not reach DingTalk now, try again later ({e}).")),
            Err(e) => Err(format!("DingTalk rejected the Client ID / Client Secret ({e}).")),
        }
    }
}

#[derive(Debug, Clone)]
struct Settings {
    client_id: String,
    client_secret: String,
    api: String,
    oapi: String,
    allow_redirects: bool,
    redirect_hosts: Vec<String>,
    group_isolation: bool,
    disable_private: bool,
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let (client_id, client_secret) = (ctx.str("clientId"), ctx.str("clientSecret"));
        if client_id.is_empty() || client_secret.is_empty() {
            return Err("The DingTalk Client ID and Client Secret are required.".into());
        }
        Ok(Self {
            client_id,
            client_secret,
            api: ctx.str_or("apiBase", API_BASE).trim_end_matches('/').to_string(),
            oapi: ctx.str_or("oapiBase", OAPI_BASE).trim_end_matches('/').to_string(),
            allow_redirects: ctx.bool("allowRemoteMediaRedirects", false),
            redirect_hosts: ctx.list("remoteMediaRedirectAllowedHosts").into_iter().map(|h| h.to_ascii_lowercase()).collect(),
            group_isolation: ctx.bool("groupUserIsolation", false),
            disable_private: ctx.bool("disablePrivateChat", false),
        })
    }
}

pub struct DingTalk {
    ctx: ChannelContext,
    cfg: Settings,
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// Client that does not follow redirects (remote media, checked by hand).
    raw: reqwest::Client,
    chats: util::InOrder,
}

/// How one stream connection ended.
enum End {
    Stopped,
    Fatal(String),
    Retry(String),
}

impl DingTalk {
    fn new(ctx: ChannelContext, cfg: Settings) -> Self {
        let raw = no_redirect_client(&ctx);
        Self { ctx, cfg, token: Default::default(), raw, chats: Default::default() }
    }

    /// The app access token (cached until 60 s before it expires).
    async fn token(&self) -> Result<String, SendError> {
        let mut slot = self.token.lock().await;
        if let Some((t, exp)) = slot.as_ref() {
            if Instant::now() < *exp {
                return Ok(t.clone());
            }
        }
        let body = json!({ "appKey": self.cfg.client_id, "appSecret": self.cfg.client_secret });
        let resp = self.ctx.http.post(format!("{}/v1.0/oauth2/accessToken", self.cfg.api)).json(&body).timeout(Duration::from_secs(30)).send().await?;
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        match v.get("accessToken").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            Some(t) if status == 200 => {
                let ttl = num(v.get("expireIn")).unwrap_or(7200).saturating_sub(60).max(60);
                *slot = Some((t.to_string(), Instant::now() + Duration::from_secs(ttl)));
                Ok(t.to_string())
            }
            _ => Err(SendError::from_status(status, format!("access token: HTTP {status} {}", api_error(&v)))),
        }
    }

    /// Ask for a stream endpoint; returns the WebSocket URL with the ticket.
    async fn open_stream(&self) -> Result<String, End> {
        let body = json!({
            "clientId": self.cfg.client_id,
            "clientSecret": self.cfg.client_secret,
            "subscriptions": [{ "type": "CALLBACK", "topic": BOT_TOPIC }],
            "ua": concat!("punibot/", env!("CARGO_PKG_VERSION")),
            "localIp": "127.0.0.1",
        });
        let url = format!("{}/v1.0/gateway/connections/open", self.cfg.api);
        let resp = match self.ctx.http.post(url).json(&body).timeout(Duration::from_secs(30)).send().await {
            Ok(r) => r,
            Err(e) => return Err(End::Retry(format!("cannot reach DingTalk: {e}"))),
        };
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if (400..500).contains(&status) && status != 429 {
            return Err(End::Fatal(format!("DingTalk rejected the Client ID / Client Secret (HTTP {status} {}).", api_error(&v))));
        }
        let endpoint = v.get("endpoint").and_then(Value::as_str).unwrap_or("");
        let ticket = v.get("ticket").and_then(Value::as_str).unwrap_or("");
        if status != 200 || endpoint.is_empty() || ticket.is_empty() {
            return Err(End::Retry(format!("DingTalk stream open failed: HTTP {status} {}", api_error(&v))));
        }
        let sep = if endpoint.contains('?') { '&' } else { '?' };
        Ok(format!("{endpoint}{sep}ticket={}", urlencoding::encode(ticket)))
    }

    async fn connection(self: &Arc<Self>, stop: &mut Stop, connected: &mut bool) -> End {
        let url = tokio::select! {
            r = self.open_stream() => match r { Ok(u) => u, Err(e) => return e },
            _ = stop.wait() => return End::Stopped,
        };
        let proxy = self.ctx.proxy_url();
        let mut socket = tokio::select! {
            r = ws::connect(&url, proxy.as_deref(), Duration::from_secs(30)) => match r {
                Ok(s) => s,
                Err(e) => return End::Retry(format!("cannot connect to the DingTalk stream: {e}")),
            },
            _ = stop.wait() => return End::Stopped,
        };
        self.ctx.set_connected(Some(format!("app {}", self.cfg.client_id)));
        *connected = true;
        let mut next_ping = Instant::now() + PING_INTERVAL;
        loop {
            tokio::select! {
                _ = stop.wait() => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                    return End::Stopped;
                }
                _ = tokio::time::sleep_until(next_ping) => {
                    next_ping = Instant::now() + PING_INTERVAL;
                    if let Err(e) = socket.send(Message::Ping(Default::default())).await {
                        return End::Retry(format!("DingTalk stream: {e}"));
                    }
                }
                m = socket.next() => {
                    let text = match m {
                        None => return End::Retry("DingTalk closed the stream".into()),
                        Some(Err(e)) => return End::Retry(format!("DingTalk stream failed: {e}")),
                        Some(Ok(Message::Text(t))) => t.as_str().to_string(),
                        Some(Ok(Message::Close(f))) => return End::Retry(format!("DingTalk closed the stream ({})", f.map(|f| f.reason.to_string()).unwrap_or_default())),
                        Some(Ok(_)) => continue,
                    };
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue };
                    match classify(&frame) {
                        Frame::Ack(ack) => {
                            if let Err(e) = socket.send(Message::Text(ack.to_string().into())).await {
                                return End::Retry(format!("DingTalk stream: {e}"));
                            }
                        }
                        Frame::BotMessage(data, ack) => {
                            // Ack first (DingTalk resends unacked messages), then handle.
                            if let Err(e) = socket.send(Message::Text(ack.to_string().into())).await {
                                return End::Retry(format!("DingTalk stream: {e}"));
                            }
                            self.dispatch(&data);
                        }
                        Frame::Disconnect => {
                            let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
                            return End::Retry("DingTalk asked to reconnect".into());
                        }
                        Frame::Ignore => {}
                    }
                }
            }
        }
    }

    /// Each conversation gets its messages in the order they come in.
    fn dispatch(self: &Arc<Self>, data: &Value) {
        let m = parse_bot_message(data);
        if m.sender_id.is_empty() {
            eprintln!("dingtalk: dropping a message without a sender id");
            return;
        }
        let is_group = m.conversation_type == "2" && !m.conversation_id.is_empty();
        let chat_id = if is_group { format!("group:{}", m.conversation_id) } else { m.sender_id.clone() };
        let session_key = (is_group && self.cfg.group_isolation).then(|| format!("dingtalk:group:{}:{}", m.conversation_id, m.sender_id));
        let (chat, words) = (session_key.clone().unwrap_or_else(|| chat_id.clone()), m.text.clone());
        self.chats.run(&chat, &words, |place| self.clone().on_message(m, is_group, chat_id, session_key, place));
    }

    async fn on_message(self: Arc<Self>, m: BotMessage, is_group: bool, chat_id: String, session_key: Option<String>, place: util::Place) {
        if !is_group && self.cfg.disable_private {
            // A hard guard before allowFrom / pairing: even allowed senders
            // are sent to a group.
            let out = Outbound::text(Target::new(chat_id), PRIVATE_CHAT_DISABLED, OutKind::Command);
            if let Err(e) = self.send(&out).await {
                eprintln!("dingtalk: private chat notice failed: {e}");
            }
            return;
        }
        let allowed = self.ctx.is_allowed(&m.sender_id);
        let mut media = Vec::new();
        if allowed {
            for (code, name) in &m.downloads {
                match self.download(code, name).await {
                    Ok(p) => media.push(p),
                    Err(e) => eprintln!("dingtalk: file download failed: {e}"),
                }
            }
        }
        let mut text = m.text.clone();
        if text.is_empty() && !media.is_empty() {
            text = if m.msgtype == "picture" { "[Image]".into() } else { "[File]".into() };
        }
        if allowed && text.is_empty() && media.is_empty() {
            eprintln!("dingtalk: empty or unsupported message type '{}'", m.msgtype);
            return;
        }
        let msg = Inbound {
            sender_id: m.sender_id.clone(),
            sender_name: Some(m.sender_name.clone()).filter(|s| !s.is_empty()),
            chat_id,
            text,
            media,
            is_dm: !is_group,
            session_key,
            meta: json!({ "sender_name": m.sender_name, "conversation_type": m.conversation_type }),
            authorized: Some(allowed),
            ..Default::default()
        };
        // (DingTalk brings only messages of a group that mention the bot.)
        if allowed && util::calls_off(&self.ctx, &*self, &msg, &place).await || !place.goes_on() {
            return;
        }
        let ch: Arc<dyn Channel> = self.clone();
        self.ctx.receive(ch, msg).await;
    }

    /// Download a received file by its download code.
    async fn download(&self, code: &str, name: &str) -> Result<PathBuf, String> {
        let token = self.token().await.map_err(|e| e.message)?;
        let resp = self
            .ctx
            .http
            .post(format!("{}/v1.0/robot/messageFiles/download", self.cfg.api))
            .header("x-acs-dingtalk-access-token", token)
            .json(&json!({ "downloadCode": code, "robotCode": self.cfg.client_id }))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        let url = v.get("downloadUrl").and_then(Value::as_str).filter(|u| !u.is_empty());
        let Some(url) = url.filter(|_| status == 200) else {
            return Err(format!("no download URL (HTTP {status} {})", api_error(&v)));
        };
        util::download(&self.ctx.http, url, None, &self.ctx.media_dir(), name, MAX_INBOUND_FILE).await
    }

    /// Send one robot message to a user or a group.
    async fn post_robot(&self, token: &str, chat_id: &str, key: &str, param: Value) -> Result<(), SendError> {
        let (path, mut body) = match chat_id.strip_prefix("group:") {
            Some(conv) => ("groupMessages/send", json!({ "openConversationId": conv })),
            None => ("oToMessages/batchSend", json!({ "userIds": [chat_id] })),
        };
        body["robotCode"] = json!(self.cfg.client_id);
        body["msgKey"] = json!(key);
        body["msgParam"] = json!(param.to_string());
        let resp = self
            .ctx
            .http
            .post(format!("{}/v1.0/robot/{path}", self.cfg.api))
            .header("x-acs-dingtalk-access-token", token)
            .json(&body)
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status != 200 {
            return Err(SendError::from_status(status, format!("DingTalk {key}: HTTP {status} {}", api_error(&v))));
        }
        match v.get("errcode").and_then(Value::as_i64) {
            None | Some(0) => Ok(()),
            Some(code) => Err(SendError::fatal(format!("DingTalk {key}: errcode {code} {}", api_error(&v)))),
        }
    }

    async fn send_media(&self, token: &str, chat_id: &str, path: &Path) -> Result<(), SendError> {
        let reference = path.to_string_lossy().to_string();
        let is_url = reference.starts_with("http://") || reference.starts_with("https://");
        let kind = upload_type(&reference);
        if kind == "image" && is_url && self.post_robot(token, chat_id, "sampleImageMsg", json!({ "photoURL": reference })).await.is_ok() {
            return Ok(());
        }
        let (data, name) = if is_url {
            self.fetch_remote(&reference).await?
        } else {
            let data = std::fs::read(path).map_err(|e| SendError::fatal(format!("cannot be read: {e}")))?;
            (data, path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
        };
        let name = if name.is_empty() { default_name(kind).to_string() } else { name };
        let (data, name) = normalize_upload(name, data);
        let mut file_type = Path::new(&name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_else(|| "bin".into());
        if file_type == "jpeg" {
            file_type = "jpg".into();
        }
        let media_id = self.upload(token, data, kind, &name).await?;
        if kind == "image" && self.post_robot(token, chat_id, "sampleImageMsg", json!({ "photoURL": media_id })).await.is_ok() {
            return Ok(());
        }
        self.post_robot(token, chat_id, "sampleFile", json!({ "mediaId": media_id, "fileName": name, "fileType": file_type })).await
    }

    async fn upload(&self, token: &str, data: Vec<u8>, kind: &str, name: &str) -> Result<String, SendError> {
        let mime = util::mime_for(Path::new(name));
        let time = util::time_for(data.len() as u64).max(Duration::from_secs(120));
        let part = reqwest::multipart::Part::bytes(data).file_name(name.to_string()).mime_str(mime).map_err(|e| SendError::fatal(e.to_string()))?;
        let url = format!("{}/media/upload?access_token={}&type={kind}", self.cfg.oapi, urlencoding::encode(token));
        let resp = self.ctx.http.post(url).multipart(reqwest::multipart::Form::new().part("media", part)).timeout(time).send().await;
        // (The address holds the token, and the model reads the error.)
        let resp = resp.map_err(reqwest::Error::without_url)?;
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status >= 400 {
            return Err(SendError::from_status(status, format!("DingTalk media upload: HTTP {status} {}", api_error(&v))));
        }
        if let Some(code) = v.get("errcode").and_then(Value::as_i64).filter(|c| *c != 0) {
            return Err(SendError::fatal(format!("DingTalk media upload: errcode {code} {}", api_error(&v))));
        }
        let sub = v.get("result").cloned().unwrap_or(Value::Null);
        [&v, &sub]
            .iter()
            .flat_map(|o| ["media_id", "mediaId"].map(|k| o.get(k).and_then(Value::as_str).map(str::to_string)))
            .flatten()
            .find(|s| !s.is_empty())
            .ok_or_else(|| SendError::fatal("DingTalk media upload returned no media id"))
    }

    /// Fetch remote media (public addresses only, redirects only when
    /// `allowRemoteMediaRedirects` and to the same or an allowed host).
    async fn fetch_remote(&self, url: &str) -> Result<(Vec<u8>, String), SendError> {
        let mut current = url.to_string();
        punibot_core::tools::web::resolve_url_target(&current, false, &[]).await.map_err(SendError::fatal)?;
        for _ in 0..=MAX_REDIRECTS {
            let resp = self.raw.get(&current).timeout(Duration::from_secs(120)).send().await?;
            let status = resp.status().as_u16();
            if (300..400).contains(&status) {
                let location = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
                let next = redirect_target(&self.cfg, &current, location.as_deref()).map_err(SendError::fatal)?;
                punibot_core::tools::web::resolve_url_target(&next, false, &[]).await.map_err(SendError::fatal)?;
                current = next;
                continue;
            }
            if status >= 400 {
                return Err(SendError::fatal(format!("media download failed: HTTP {status}")));
            }
            let data = read_limited(resp, MAX_REMOTE_MEDIA).await?;
            let name = reqwest::Url::parse(url).ok().and_then(|u| u.path_segments().and_then(|mut s| s.next_back().map(str::to_string))).unwrap_or_default();
            return Ok((data, urlencoding::decode(&name).map(|c| c.into_owned()).unwrap_or(name)));
        }
        Err(SendError::fatal("media download: too many redirects"))
    }
}

#[async_trait]
impl Channel for DingTalk {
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
                    eprintln!("dingtalk: {e}; reconnecting");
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
        let token = self.token().await?;
        let chat_id = msg.target.chat_id.as_str();
        let mut text = msg.text.trim().to_string();
        for row in &msg.buttons {
            text.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        let text = text.trim().to_string();
        let mut parts = util::Parts::new();
        if !text.is_empty() {
            // In groups, name the sender in a header so they spot the reply
            // (markdown robot messages cannot really @ someone).
            let header = match msg.target.meta_str("sender_name") {
                Some(name) if chat_id.starts_with("group:") && msg.kind == OutKind::Answer && !msg.proactive => {
                    Some(escape_sender_name(name)).filter(|n| !n.is_empty())
                }
                _ => None,
            };
            let text = match header {
                Some(n) => format!("# @{n}\n\n{text}"),
                None => text,
            };
            for part in split_message(&text, MAX_TEXT, false) {
                let param = json!({ "text": part, "title": "punibot" });
                while parts.piece(&part, self.post_robot(&token, chat_id, "sampleMarkdown", param.clone()).await).await? {}
            }
        }
        for p in &msg.media {
            while parts.file(p, self.send_media(&token, chat_id, p).await).await {}
        }
        parts.end()
    }
}

// ---------------------------------------------------------------------------
// Stream frames

#[derive(Debug, PartialEq)]
enum Frame {
    /// Answer this right away.
    Ack(Value),
    /// A bot message (the parsed `data`) and its ack.
    BotMessage(Value, Value),
    /// The server is about to close the connection.
    Disconnect,
    Ignore,
}

fn ack(frame: &Value, data: String) -> Value {
    json!({
        "code": 200,
        "headers": { "contentType": "application/json", "messageId": frame.pointer("/headers/messageId").cloned().unwrap_or(Value::Null) },
        "message": "OK",
        "data": data,
    })
}

fn classify(frame: &Value) -> Frame {
    let topic = frame.pointer("/headers/topic").and_then(Value::as_str).unwrap_or("");
    let data = frame.get("data").and_then(Value::as_str).unwrap_or("");
    match frame.get("type").and_then(Value::as_str).unwrap_or("") {
        "SYSTEM" if topic == "disconnect" => Frame::Disconnect,
        "SYSTEM" if topic == "ping" => Frame::Ack(ack(frame, data.to_string())),
        "SYSTEM" => Frame::Ignore,
        "EVENT" => Frame::Ack(ack(frame, json!({ "status": "SUCCESS", "message": "success" }).to_string())),
        "CALLBACK" => {
            let reply = ack(frame, json!({ "response": "OK" }).to_string());
            match serde_json::from_str::<Value>(data) {
                Ok(d) if topic == BOT_TOPIC && d.is_object() => Frame::BotMessage(d, reply),
                _ => Frame::Ack(reply),
            }
        }
        _ => Frame::Ignore,
    }
}

/// A chatbot message, as nanobot's handler reads it.
#[derive(Debug, Default, PartialEq)]
struct BotMessage {
    msgtype: String,
    text: String,
    sender_id: String,
    sender_name: String,
    conversation_type: String,
    conversation_id: String,
    /// (download code, file name)
    downloads: Vec<(String, String)>,
}

fn parse_bot_message(d: &Value) -> BotMessage {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    let content = d.get("content").cloned().unwrap_or(Value::Null);
    let msgtype = s(d.get("msgtype"));
    let mut text = s(d.pointer("/text/content"));
    if text.is_empty() {
        text = s(content.get("recognition"));
    }
    let mut downloads = Vec::new();
    match msgtype.as_str() {
        "picture" => {
            let code = s(content.get("downloadCode").or(content.get("pictureDownloadCode")));
            if !code.is_empty() {
                downloads.push((code, "image.jpg".to_string()));
            }
        }
        "file" => {
            let code = s(content.get("downloadCode").or(d.get("downloadCode")));
            let name = s(content.get("fileName").or(d.get("fileName")));
            if !code.is_empty() {
                downloads.push((code, if name.is_empty() { "file".into() } else { name }));
            }
        }
        "richText" => {
            for item in content.get("richText").and_then(Value::as_array).into_iter().flatten().filter(|i| i.is_object()) {
                let t = s(item.get("text"));
                if !t.is_empty() {
                    let formatted = match item.get("type").and_then(Value::as_str).unwrap_or("") {
                        "bold" => format!("**{t}**"),
                        "italic" => format!("*{t}*"),
                        "inlineCode" => format!("`{t}`"),
                        "pre" => format!("```\n{t}\n```"),
                        _ => t,
                    };
                    text = if text.is_empty() { formatted } else { format!("{text} {formatted}") };
                }
                let code = s(item.get("downloadCode"));
                if !code.is_empty() {
                    let name = s(item.get("fileName"));
                    let fallback = if item.get("type").and_then(Value::as_str) == Some("picture") { "image.jpg" } else { "file" };
                    downloads.push((code, if name.is_empty() { fallback.into() } else { name }));
                }
            }
        }
        _ => {}
    }
    let staff = s(d.get("senderStaffId"));
    let conv = s(d.get("conversationId"));
    BotMessage {
        msgtype,
        text,
        sender_id: if staff.is_empty() { s(d.get("senderId")) } else { staff },
        sender_name: s(d.get("senderNick")),
        conversation_type: s(d.get("conversationType")),
        conversation_id: if conv.is_empty() { s(d.get("openConversationId")) } else { conv },
        downloads,
    }
}

// ---------------------------------------------------------------------------
// Helpers

fn num(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn api_error(v: &Value) -> String {
    ["message", "errmsg", "code"].iter().find_map(|k| v.get(*k).filter(|x| !x.is_null()).map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))).unwrap_or_default()
}

fn no_redirect_client(ctx: &ChannelContext) -> reqwest::Client {
    let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(15));
    if let Some(p) = ctx.proxy_url().and_then(|p| reqwest::Proxy::all(p).ok()) {
        b = b.proxy(p);
    }
    b.build().unwrap_or_else(|_| ctx.http.clone())
}

async fn read_limited(resp: reqwest::Response, max: u64) -> Result<Vec<u8>, SendError> {
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(SendError::fatal(format!("media is larger than {max} bytes")));
    }
    let mut data = Vec::new();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        data.extend_from_slice(&chunk?);
        if data.len() as u64 > max {
            return Err(SendError::fatal(format!("media is larger than {max} bytes")));
        }
    }
    Ok(data)
}

/// Where a media redirect may go (before the address check).
fn redirect_target(cfg: &Settings, current: &str, location: Option<&str>) -> Result<String, String> {
    if !cfg.allow_redirects {
        return Err(format!("media download redirect refused ({current})"));
    }
    let location = location.filter(|l| !l.is_empty()).ok_or("media download redirect without Location")?;
    let base = reqwest::Url::parse(current).map_err(|e| e.to_string())?;
    let next = base.join(location).map_err(|e| format!("bad redirect: {e}"))?;
    let (cur_host, next_host) = (base.host_str().unwrap_or("").to_ascii_lowercase(), next.host_str().unwrap_or("").to_ascii_lowercase());
    if next_host.is_empty() || (next_host != cur_host && !cfg.redirect_hosts.contains(&next_host)) {
        return Err(format!("media download cross-host redirect refused ({next})"));
    }
    Ok(next.to_string())
}

fn extension(reference: &str) -> String {
    let path = reqwest::Url::parse(reference).ok().filter(|u| u.scheme().starts_with("http")).map(|u| u.path().to_string()).unwrap_or_else(|| reference.to_string());
    Path::new(&path).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// DingTalk media type for an upload.
fn upload_type(reference: &str) -> &'static str {
    match extension(reference).as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" => "image",
        "amr" | "mp3" | "wav" | "ogg" | "m4a" | "aac" => "voice",
        "mp4" | "mov" | "avi" | "mkv" | "webm" => "video",
        _ => "file",
    }
}

fn default_name(kind: &str) -> &'static str {
    match kind {
        "image" => "image.jpg",
        "voice" => "audio.amr",
        "video" => "video.mp4",
        _ => "file.bin",
    }
}

/// DingTalk refuses raw HTML attachments: send those zipped.
fn normalize_upload(name: String, data: Vec<u8>) -> (Vec<u8>, String) {
    let ext = Path::new(&name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext != "html" && ext != "htm" {
        return (data, name);
    }
    let stem = Path::new(&name).file_stem().map(|s| s.to_string_lossy().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "attachment".into());
    (zip_one(&name, &data), format!("{stem}.zip"))
}

/// A zip archive holding one stored (uncompressed) file.
fn zip_one(name: &str, data: &[u8]) -> Vec<u8> {
    let crc = crc32(data);
    let (n, size) = (name.len() as u16, data.len() as u32);
    let mut out = Vec::with_capacity(data.len() + 2 * name.len() + 100);
    let common = |out: &mut Vec<u8>| {
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0x21u16.to_le_bytes()); // date 1980-01-01
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
    };
    out.extend_from_slice(&0x04034b50u32.to_le_bytes());
    common(&mut out);
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    let cd_start = out.len() as u32;
    out.extend_from_slice(&0x02014b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes()); // made by
    common(&mut out);
    out.extend_from_slice(&[0u8; 10]); // comment length, disk, internal and external attributes
    out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    out.extend_from_slice(name.as_bytes());
    let cd_len = out.len() as u32 - cd_start;
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A sender name made safe for a markdown header.
fn escape_sender_name(name: &str) -> String {
    let normalized: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(SENDER_NAME_MAX).collect();
    normalized.chars().fold(String::new(), |mut out, c| {
        if r"\`*_{}[]()<>#+-.!|~".contains(c) {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            client_id: "id".into(),
            client_secret: "s".into(),
            api: API_BASE.into(),
            oapi: OAPI_BASE.into(),
            allow_redirects: false,
            redirect_hosts: vec!["cdn.example.com".into()],
            group_isolation: false,
            disable_private: false,
        }
    }

    #[test]
    fn frames_are_acked() {
        let ping = json!({ "type": "SYSTEM", "headers": { "topic": "ping", "messageId": "m1" }, "data": "{\"opaque\":\"x\"}" });
        assert_eq!(
            classify(&ping),
            Frame::Ack(json!({ "code": 200, "headers": { "contentType": "application/json", "messageId": "m1" }, "message": "OK", "data": "{\"opaque\":\"x\"}" }))
        );
        assert_eq!(classify(&json!({ "type": "SYSTEM", "headers": { "topic": "disconnect" } })), Frame::Disconnect);
        let cb = json!({ "type": "CALLBACK", "headers": { "topic": BOT_TOPIC, "messageId": "m2" }, "data": "{\"msgtype\":\"text\"}" });
        let Frame::BotMessage(d, a) = classify(&cb) else { panic!() };
        assert_eq!(d, json!({ "msgtype": "text" }));
        assert_eq!(a["data"], "{\"response\":\"OK\"}");
        assert_eq!(a["headers"]["messageId"], "m2");
        // Broken data is still acked so DingTalk does not resend it.
        let bad = json!({ "type": "CALLBACK", "headers": { "topic": BOT_TOPIC, "messageId": "m3" }, "data": "nope" });
        assert!(matches!(classify(&bad), Frame::Ack(_)));
        assert!(matches!(classify(&json!({ "type": "EVENT", "headers": {} })), Frame::Ack(_)));
        assert_eq!(classify(&json!({ "x": 1 })), Frame::Ignore);
    }

    #[test]
    fn bot_messages() {
        let m = parse_bot_message(&json!({
            "msgtype": "text", "text": { "content": " hello " }, "senderStaffId": "staff1", "senderId": "$:x",
            "senderNick": "Alice", "conversationType": "2", "conversationId": "cid",
        }));
        assert_eq!((m.text.as_str(), m.sender_id.as_str(), m.conversation_id.as_str()), ("hello", "staff1", "cid"));

        let voice = parse_bot_message(&json!({ "msgtype": "audio", "content": { "recognition": "spoken" }, "senderId": "u" }));
        assert_eq!((voice.text.as_str(), voice.sender_id.as_str()), ("spoken", "u"));

        let pic = parse_bot_message(&json!({ "msgtype": "picture", "content": { "downloadCode": "dc" } }));
        assert_eq!(pic.downloads, vec![("dc".to_string(), "image.jpg".to_string())]);
        let file = parse_bot_message(&json!({ "msgtype": "file", "content": { "downloadCode": "fc", "fileName": "a.pdf" } }));
        assert_eq!(file.downloads, vec![("fc".to_string(), "a.pdf".to_string())]);

        let rich = parse_bot_message(&json!({ "msgtype": "richText", "content": { "richText": [
            { "text": "plain" }, { "text": "b", "type": "bold" }, { "text": "c", "type": "inlineCode" },
            { "type": "picture", "downloadCode": "p1" }, { "text": "cap", "downloadCode": "f1", "fileName": "x.txt" }, "junk",
        ] } }));
        assert_eq!(rich.text, "plain **b** `c` cap");
        assert_eq!(rich.downloads, vec![("p1".into(), "image.jpg".into()), ("f1".into(), "x.txt".into())]);
    }

    #[test]
    fn sender_names_are_escaped() {
        assert_eq!(escape_sender_name("  Bob\n [admin]*  "), r"Bob \[admin\]\*");
        assert_eq!(escape_sender_name(&"x".repeat(200)).len(), SENDER_NAME_MAX);
    }

    #[test]
    fn redirect_rules() {
        let mut cfg = settings();
        assert!(redirect_target(&cfg, "https://a.com/x.png", Some("/y.png")).is_err());
        cfg.allow_redirects = true;
        assert_eq!(redirect_target(&cfg, "https://a.com/x.png", Some("/y.png")).unwrap(), "https://a.com/y.png");
        assert!(redirect_target(&cfg, "https://a.com/x.png", Some("https://evil.com/y")).is_err());
        assert!(redirect_target(&cfg, "https://a.com/x.png", None).is_err());
        assert_eq!(redirect_target(&cfg, "https://a.com/x", Some("https://CDN.example.com/z")).unwrap(), "https://cdn.example.com/z");
    }

    /// The line breaks while a file goes up: that can be tried again, and the
    /// error, which the model and the chat get to see, does not tell the token.
    #[tokio::test]
    async fn a_lost_upload_keeps_the_token_to_itself() {
        let root = std::env::temp_dir().join(format!("dingtalk-lost-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = punibot_core::config::Config::default();
        let state = punibot_core::state::AppState::new(cfg.clone(), punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        // Hangs up on everybody.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oapi = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { while listener.accept().await.is_ok() {} });
        let bot = DingTalk::new(ChannelContext::new(state, "dingtalk", Default::default(), &cfg), Settings { oapi, ..settings() });
        let e = bot.upload("SECRET-TOKEN", vec![1, 2, 3], "file", "a.bin").await.unwrap_err();
        assert!(e.retryable && e.message.contains("error sending request"), "{e}");
        assert!(!e.message.contains("SECRET-TOKEN") && !e.message.contains("access_token"), "{e}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn upload_types_and_html_zip() {
        assert_eq!(upload_type("https://x.com/a/b.PNG?x=1"), "image");
        assert_eq!(upload_type("C:\\tmp\\v.mp4"), "video");
        assert_eq!(upload_type("a.amr"), "voice");
        assert_eq!(upload_type("a.pdf"), "file");
        let (data, name) = normalize_upload("page.html".into(), b"<p>hi</p>".to_vec());
        assert_eq!(name, "page.zip");
        assert_eq!(&data[..4], b"PK\x03\x04");
        // End of central directory: one entry, offsets consistent.
        let eocd = data.len() - 22;
        assert_eq!(&data[eocd..eocd + 4], &0x06054b50u32.to_le_bytes());
        let cd_start = u32::from_le_bytes(data[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let cd_len = u32::from_le_bytes(data[eocd + 12..eocd + 16].try_into().unwrap()) as usize;
        assert_eq!(cd_start + cd_len, eocd);
        assert_eq!(&data[cd_start..cd_start + 4], &0x02014b50u32.to_le_bytes());
        assert_eq!(cd_len, 46 + "page.html".len());
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let (same, n) = normalize_upload("a.txt".into(), b"x".to_vec());
        assert_eq!((same, n.as_str()), (b"x".to_vec(), "a.txt"));
    }
}
