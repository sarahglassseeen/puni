//! Mattermost: REST API v4 plus the `/api/v4/websocket` event stream (port
//! of nanobot's `channels/mattermost/runtime.py`).
//!
//! Inbound: `posted` events. DMs follow `dm.enabled` / `dm.policy` /
//! `dm.allowFrom`; channels follow `groupPolicy` (top-level posts) or
//! `groupPolicyInThread` (replies), each `open`, `mention` or `allowlist`
//! (`groupAllowFrom` channel ids). `allowFromMatchMode` (`id`, `username`,
//! `email`) says what `allowFrom` / `dm.allowFrom` entries are. Senders the
//! driver cannot authorize itself go through core's `allowFrom` + pairing.
//!
//! Outbound: posts (split at 16383 chars), files uploaded first and attached
//! with `file_ids`, replies in the thread (`replyInThread`), streaming by
//! editing the post, and `reactEmoji` / `doneEmoji` on the user's post while
//! a turn runs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::text::{is_bare_command, split_message};
use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, Outbound, SendError, Stop, Target};
use punibot_core::say;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMsg;

use crate::util::{self, beside::{about_a_topic, Beside}};

pub const MAX_MESSAGE_LEN: usize = 16383;
const PING_EVERY: Duration = Duration::from_secs(20);
const SILENCE_LIMIT: Duration = Duration::from_secs(60);

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "mattermost"
    }
    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        Ok(Arc::new(Mattermost::new(ctx)?))
    }
    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let mm = Mattermost::new(ctx.clone())?;
        let (_, username) = mm.whoami().await.map_err(|e| e.message)?;
        Ok(format!("bot @{username}"))
    }
}

// ---------------------------------------------------------------------------
// Config and pure policy helpers

#[derive(Debug, Clone)]
struct Cfg {
    server: String,
    token: String,
    team_id: String,
    match_mode: String,
    allow_from: Vec<String>,
    group_policy: String,
    thread_policy: String,
    group_allow: Vec<String>,
    reply_in_thread: bool,
    thread_context: bool,
    thread_context_limit: usize,
    streaming: bool,
    react_emoji: String,
    done_emoji: String,
    dm_enabled: bool,
    dm_policy: String,
    dm_allow: Vec<String>,
    max_media_bytes: u64,
}

impl Cfg {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let mut server = ctx.str("serverUrl").trim_end_matches('/').to_string();
        let token = ctx.str("token");
        if server.is_empty() || token.is_empty() {
            return Err("Mattermost needs serverUrl and token.".into());
        }
        if !server.contains("://") {
            server = format!("https://{server}");
        }
        let group_policy = ctx.str_or("groupPolicy", "mention").to_lowercase();
        // Python: the thread policy inherits groupPolicy unless set.
        let thread_policy = match ctx.str("groupPolicyInThread") {
            s if s.is_empty() => group_policy.clone(),
            s => s.to_lowercase(),
        };
        Ok(Self {
            server,
            token,
            team_id: ctx.str("teamId"),
            match_mode: ctx.str_or("allowFromMatchMode", "id").to_lowercase(),
            allow_from: ctx.list("allowFrom"),
            group_policy,
            thread_policy,
            group_allow: ctx.list("groupAllowFrom"),
            reply_in_thread: ctx.bool("replyInThread", true),
            thread_context: ctx.bool("includeThreadContext", true),
            thread_context_limit: ctx.int("threadContextLimit", 20).clamp(1, 200) as usize,
            streaming: ctx.bool("streaming", true),
            react_emoji: ctx.str_or("reactEmoji", "eyes").trim_matches(':').to_string(),
            done_emoji: ctx.str_or("doneEmoji", "white_check_mark").trim_matches(':').to_string(),
            dm_enabled: ctx.bool("dm.enabled", true),
            dm_policy: ctx.str_or("dm.policy", "open").to_lowercase(),
            dm_allow: ctx.list("dm.allowFrom"),
            max_media_bytes: ctx.int("maxMediaBytes", 20 * 1024 * 1024).max(0) as u64,
        })
    }
}

fn ws_url(server: &str) -> String {
    let base = if let Some(rest) = server.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = server.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        server.to_string()
    };
    format!("{base}/api/v4/websocket")
}

fn channel_type(code: &str) -> &'static str {
    match code {
        "D" => "dm",
        "G" => "group",
        "P" => "private",
        _ => "public",
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte ranges of `@username` not glued to other word characters or `@`
/// (Python: `(?<![@\w])@name(?![@\w])`, here case-insensitive).
fn mention_spans(text: &str, username: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if username.is_empty() {
        return out;
    }
    let glued = |c: Option<char>| c.is_some_and(|c| c == '@' || is_word(c));
    let mut from = 0;
    while let Some(start) = text[from..].find('@').map(|i| i + from) {
        from = start + 1;
        let Some(len) = name_len(&text[from..], username) else { continue };
        let end = from + len;
        if !glued(text[..start].chars().next_back()) && !glued(text[end..].chars().next()) {
            out.push((start, end));
        }
        from = end;
    }
    out
}

/// How many bytes at the start of `text` say `name`, in whatever case. Compared
/// letter by letter in the text itself: in a lowercased copy the letters stand
/// elsewhere (`İ` grows, `ẞ` shrinks), so a place found there can lie in the
/// middle of a letter here. A cut in it ends the whole app, and anybody who can
/// write to the bot could send such a message.
fn name_len(text: &str, name: &str) -> Option<usize> {
    let mut left = name.chars().flat_map(char::to_lowercase).peekable();
    for (i, c) in text.char_indices() {
        if left.peek().is_none() {
            return Some(i);
        }
        if !c.to_lowercase().all(|l| left.next() == Some(l)) {
            return None;
        }
    }
    left.peek().is_none().then_some(text.len())
}

fn is_mentioned(text: &str, username: &str) -> bool {
    !mention_spans(text, username).is_empty()
}

/// Remove `@username` mentions (and the spaces after them).
fn strip_mention(text: &str, username: &str) -> String {
    let spans = mention_spans(text, username);
    if spans.is_empty() {
        return text.trim().to_string();
    }
    let mut out = String::new();
    let mut last = 0;
    for (s, e) in spans {
        out.push_str(&text[last..s]);
        last = e + text[e..].len() - text[e..].trim_start().len();
    }
    out.push_str(&text[last..]);
    out.trim().to_string()
}

/// Whether a channel post should be answered (Python `_should_respond_in_channel`
/// plus the `allowlist` channel check of `_is_allowed`).
fn should_respond(cfg: &Cfg, text: &str, channel_id: &str, in_thread: bool, username: &str) -> bool {
    if cfg.group_policy == "allowlist" && !cfg.group_allow.iter().any(|c| c == channel_id) {
        return false;
    }
    match if in_thread { cfg.thread_policy.as_str() } else { cfg.group_policy.as_str() } {
        "open" => true,
        "mention" => is_mentioned(text, username),
        "allowlist" => cfg.group_allow.iter().any(|c| c == channel_id),
        _ => false,
    }
}

/// Text shown before the current message with earlier posts of the thread.
fn format_thread_context(lines: &[String], text: &str) -> String {
    if lines.is_empty() {
        return text.to_string();
    }
    let before = format!("Mattermost thread context before this mention:\n{}", lines.join("\n"));
    // (`/goal <task>` is a command only at the beginning.)
    let task = text.split_whitespace().next().is_some_and(is_bare_command);
    if task { format!("{text}\n\n{before}") } else { format!("{before}\n\nCurrent message:\n{text}") }
}

fn buttons_as_text(text: &str, buttons: &[Vec<String>]) -> String {
    if buttons.is_empty() {
        return text.to_string();
    }
    let rows: Vec<String> = buttons.iter().map(|r| r.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")).collect();
    format!("{}\n\n{}", text.trim_end(), rows.join("\n"))
}

/// How long a post may wait for its turn, while another one runs. A turn that begins
/// later is that of a job: the post is only the newest there is in the chat, maybe a
/// command of yesterday.
const OWN_TURN: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mark {
    /// It came then, and no turn has begun with it.
    Came(Instant),
    /// A turn answers it. Whether it carries `reactEmoji`.
    Works(bool),
}

/// Posts that have come in, and those a running turn answers.
#[derive(Default)]
struct Marks(HashMap<String, Mark>);

impl Marks {
    fn came(&mut self, post: &str, when: Instant) {
        // (No turn begins with a command, or with what another turn has read.)
        self.0.retain(|_, m| !matches!(m, Mark::Came(at) if at.elapsed() >= OWN_TURN));
        self.0.insert(post.to_string(), Mark::Came(when));
    }

    /// A turn begins with this post. Returns whether it is to be marked.
    fn begins(&mut self, post: &str) -> bool {
        let own = matches!(self.0.get(post), Some(Mark::Came(at)) if at.elapsed() < OWN_TURN);
        self.0.insert(post.to_string(), Mark::Works(own));
        own
    }
}

// ---------------------------------------------------------------------------
// Driver

pub struct Mattermost {
    ctx: ChannelContext,
    cfg: Cfg,
    /// (user id, username) of the bot.
    bot: Mutex<(String, String)>,
    users: Mutex<HashMap<String, Value>>,
    /// channel id -> (type, team id)
    channels: Mutex<HashMap<String, (String, String)>>,
    /// stream key -> posts shown so far: (post id, message)
    streams: Mutex<HashMap<String, Vec<(String, String)>>>,
    thread_context_done: Mutex<HashSet<String>>,
    marks: Mutex<Marks>,
    /// Last inbound task per channel, so messages of one chat stay in order.
    chains: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl Mattermost {
    fn new(ctx: ChannelContext) -> Result<Self, String> {
        let cfg = Cfg::from_ctx(&ctx)?;
        Ok(Self {
            ctx,
            cfg,
            bot: Mutex::new(Default::default()),
            users: Default::default(),
            channels: Default::default(),
            streams: Default::default(),
            thread_context_done: Default::default(),
            marks: Default::default(),
            chains: Default::default(),
        })
    }

    fn bot(&self) -> (String, String) {
        self.bot.lock().unwrap().clone()
    }

    // -- REST ---------------------------------------------------------------

    fn url(&self, path: &str) -> String {
        format!("{}/api/v4{path}", self.cfg.server)
    }

    async fn api(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, SendError> {
        let mut req = self.ctx.http.request(method, self.url(path)).bearer_auth(&self.cfg.token).timeout(Duration::from_secs(30));
        if let Some(b) = body {
            req = req.json(&b);
        }
        parse_response(req.send().await?).await
    }

    async fn get(&self, path: &str) -> Result<Value, SendError> {
        self.api(Method::GET, path, None).await
    }

    async fn whoami(&self) -> Result<(String, String), SendError> {
        let me = self.get("/users/me").await?;
        let id = me["id"].as_str().unwrap_or_default().to_string();
        if id.is_empty() {
            return Err(SendError::fatal("Mattermost /users/me returned no user id"));
        }
        Ok((id, me["username"].as_str().unwrap_or_default().to_string()))
    }

    async fn user(&self, user_id: &str) -> Option<Value> {
        if let Some(u) = self.users.lock().unwrap().get(user_id) {
            return Some(u.clone());
        }
        match self.get(&format!("/users/{}", urlencoding::encode(user_id))).await {
            Ok(u) => {
                self.users.lock().unwrap().insert(user_id.to_string(), u.clone());
                Some(u)
            }
            Err(e) => {
                eprintln!("mattermost: cannot look up user {user_id}: {e}");
                None
            }
        }
    }

    async fn username(&self, user_id: &str) -> Option<String> {
        self.user(user_id).await.and_then(|u| u["username"].as_str().map(str::to_string)).filter(|s| !s.is_empty())
    }

    /// Python `_match_sender`: whether `list` lets the sender in.
    async fn match_sender(&self, sender_id: &str, list: &[String]) -> bool {
        list.iter().any(|a| a == "*") || self.own_entry(sender_id, list).await.is_some()
    }

    /// The entry of `list` that is the sender's own: his id, username or email
    /// (per `allowFromMatchMode`).
    async fn own_entry(&self, sender_id: &str, list: &[String]) -> Option<String> {
        if list.iter().all(|a| a == "*") {
            return None;
        }
        let own = match self.cfg.match_mode.as_str() {
            "username" => {
                let name = self.username(sender_id).await?;
                list.iter().find(|a| a.trim_start_matches('@').eq_ignore_ascii_case(&name))
            }
            "email" => {
                let email = self.user(sender_id).await.and_then(|u| u["email"].as_str().map(str::to_lowercase)).filter(|e| !e.is_empty())?;
                list.iter().find(|a| a.to_lowercase() == email)
            }
            _ => list.iter().find(|a| a.as_str() == sender_id),
        };
        own.cloned()
    }

    async fn channel_info(&self, channel_id: &str) -> (String, String) {
        if let Some(c) = self.channels.lock().unwrap().get(channel_id) {
            return c.clone();
        }
        match self.get(&format!("/channels/{}", urlencoding::encode(channel_id))).await {
            Ok(c) => {
                let info = (channel_type(c["type"].as_str().unwrap_or("")).to_string(), c["team_id"].as_str().unwrap_or("").to_string());
                self.channels.lock().unwrap().insert(channel_id.to_string(), info.clone());
                info
            }
            Err(_) => ("public".into(), String::new()),
        }
    }

    async fn create_post(&self, channel_id: &str, message: &str, root_id: Option<&str>, file_ids: &[String]) -> Result<String, SendError> {
        let mut body = json!({ "channel_id": channel_id, "message": message });
        if let Some(r) = root_id.filter(|r| !r.is_empty()) {
            body["root_id"] = json!(r);
        }
        if !file_ids.is_empty() {
            body["file_ids"] = json!(file_ids);
        }
        let post = self.api(Method::POST, "/posts", Some(body)).await?;
        Ok(post["id"].as_str().unwrap_or_default().to_string())
    }

    async fn upload(&self, channel_id: &str, path: &std::path::Path) -> Result<String, SendError> {
        let meta = std::fs::metadata(path).map_err(|e| SendError::fatal(format!("cannot be read: {e}")))?;
        if !meta.is_file() {
            return Err(SendError::fatal("it is not a file"));
        }
        let part = util::file_part(path).map_err(SendError::fatal)?;
        let form = reqwest::multipart::Form::new().text("channel_id", channel_id.to_string()).part("files", part);
        let resp = self.ctx.http.post(self.url("/files")).bearer_auth(&self.cfg.token).multipart(form).timeout(Duration::from_secs(300)).send().await?;
        let data = parse_response(resp).await?;
        data["file_infos"][0]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| SendError::fatal(format!("Mattermost upload returned no file id for {}", path.display())))
    }

    /// The same with as many tries as a message has: a file that fails here is
    /// left out, and nobody tries it again.
    async fn upload_surely(&self, channel_id: &str, path: &std::path::Path) -> Result<String, SendError> {
        for wait in [1, 2] {
            match util::patiently(|| self.upload(channel_id, path)).await {
                Err(e) if e.retryable => tokio::time::sleep(Duration::from_secs(wait)).await,
                r => return r,
            }
        }
        self.upload(channel_id, path).await
    }

    async fn download(&self, file_id: &str) -> Result<PathBuf, String> {
        let info = self.get(&format!("/files/{}/info", urlencoding::encode(file_id))).await.map_err(|e| e.message)?;
        let name = info["name"].as_str().unwrap_or(file_id).to_string();
        if info["size"].as_u64().is_some_and(|s| s > self.cfg.max_media_bytes) {
            return Err(format!("[attachment: {name} - too large]"));
        }
        let auth = format!("Bearer {}", self.cfg.token);
        let url = self.url(&format!("/files/{}", urlencoding::encode(file_id)));
        util::download(&self.ctx.http, &url, Some(&auth), &self.ctx.media_dir(), &name, self.cfg.max_media_bytes)
            .await
            .map_err(|e| format!("[attachment: {name} - {e}]"))
    }

    async fn react(&self, post_id: &str, emoji: &str, add: bool) {
        let (bot_id, _) = self.bot();
        if bot_id.is_empty() || emoji.is_empty() || post_id.is_empty() {
            return;
        }
        let r = if add {
            self.api(Method::POST, "/reactions", Some(json!({ "user_id": bot_id, "post_id": post_id, "emoji_name": emoji }))).await
        } else {
            self.api(Method::DELETE, &format!("/users/{bot_id}/posts/{}/reactions/{}", urlencoding::encode(post_id), urlencoding::encode(emoji)), None).await
        };
        if let Err(e) = r {
            eprintln!("mattermost: reaction {emoji} failed: {e}");
        }
    }

    fn root_of<'a>(&self, target: &'a Target) -> Option<&'a str> {
        if self.cfg.reply_in_thread {
            target.meta_str("root_id")
        } else {
            None
        }
    }

    // -- inbound -------------------------------------------------------------

    /// Run `fut` after the previous inbound task of the same chat.
    fn enqueue<F>(&self, chat: &str, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut chains = self.chains.lock().unwrap();
        chains.retain(|_, h| !h.is_finished());
        let prev = chains.remove(chat);
        let h = tokio::spawn(async move {
            if let Some(p) = prev {
                let _ = p.await;
            }
            fut.await
        });
        chains.insert(chat.to_string(), h);
    }

    async fn on_posted(self: Arc<Self>, data: Value, broadcast: Value) {
        let post: Value = match &data["post"] {
            Value::String(s) => match serde_json::from_str(s) {
                Ok(v) => v,
                Err(_) => return,
            },
            v => v.clone(),
        };
        let s = |k: &str| post[k].as_str().unwrap_or("").to_string();
        if s("type").starts_with("system_") {
            return;
        }
        let (sender, channel_id, post_id, root_id) = (s("user_id"), s("channel_id"), s("id"), s("root_id"));
        let (bot_id, bot_name) = self.bot();
        if sender.is_empty() || channel_id.is_empty() || sender == bot_id {
            return;
        }
        let ctype = channel_type(data["channel_type"].as_str().unwrap_or(""));
        let is_dm = ctype == "dm";
        if !self.cfg.team_id.is_empty() && !is_dm {
            let mut team = broadcast["team_id"].as_str().unwrap_or("").to_string();
            if team.is_empty() {
                team = self.channel_info(&channel_id).await.1;
            }
            if team != self.cfg.team_id {
                return;
            }
        }
        let text = s("message");
        // Authorized by this driver's own lists (core still checks the rest).
        let mut pre_auth = false;
        if is_dm {
            if !self.cfg.dm_enabled {
                return;
            }
            if self.cfg.dm_policy == "allowlist" && self.match_sender(&sender, &self.cfg.dm_allow).await {
                pre_auth = true;
            }
        } else {
            if !should_respond(&self.cfg, &text, &channel_id, !root_id.is_empty(), &bot_name) {
                return;
            }
            // A channel on the allowlist is allowed as a whole (Python `_is_allowed`).
            pre_auth = self.cfg.group_policy == "allowlist";
        }
        if !pre_auth && self.cfg.match_mode != "id" && self.match_sender(&sender, &self.cfg.allow_from).await {
            pre_auth = true;
        }
        let allowed = pre_auth || self.ctx.is_allowed(&sender);
        // Core knows him by his id alone: `/pairing` is for people with an
        // entry of their own, not for whoever a channel or `*` lets in.
        let own = if is_dm { self.own_entry(&sender, &[self.cfg.dm_allow.as_slice(), self.cfg.allow_from.as_slice()].concat()).await } else { None };

        let mut text = strip_mention(&text, &bot_name);
        let thread_ts = if !root_id.is_empty() {
            Some(root_id.clone())
        } else if self.cfg.reply_in_thread && !is_dm {
            Some(post_id.clone())
        } else {
            None
        };
        let session_key = thread_ts.as_ref().map(|t| format!("mattermost:{channel_id}:{t}"));
        let mut media = Vec::new();
        let mut notes = Vec::new();
        if allowed {
            for fid in post["file_ids"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                match self.download(fid).await {
                    Ok(p) => media.push(p),
                    Err(note) => notes.push(note),
                }
            }
            if !notes.is_empty() {
                text = format!("{}\n{}", text, notes.join("\n")).trim().to_string();
            }
            if !root_id.is_empty() && self.cfg.thread_context {
                // (With the thread in front of it a command would be none any more.)
                if !is_bare_command(&text) {
                    text = self.with_thread_context(text, &channel_id, &root_id, &post_id).await;
                } else if matches!(about_a_topic(&text).as_deref(), Some("/new" | "/reset")) {
                    // What was said before does not come back behind it.
                    self.thread_context_done.lock().unwrap().insert(format!("{channel_id}:{root_id}"));
                }
            }
            self.marks.lock().unwrap().came(&post_id, Instant::now());
        }
        let sender_name = if allowed { self.username(&sender).await } else { None };
        let msg = Inbound {
            authorized: Some(allowed),
            sender_id: sender.clone(),
            sender_name,
            chat_id: channel_id,
            text,
            media,
            is_dm,
            authorization_id: own,
            session_key,
            meta: json!({ "post_id": post_id, "root_id": thread_ts.unwrap_or_default(), "channel_type": ctype, "sender_id": sender }),
        };
        if allowed && self.command_beside(&msg, !root_id.is_empty()).await {
            return;
        }
        self.deliver(msg, pre_auth).await;
    }

    /// Does what a command says that stands at the top of a channel: a post there begins
    /// a thread, which is a conversation of its own, so it is about the work that runs
    /// beside it (`util::beside`). The reply stands in a thread below it, and whoever
    /// answers there (`in_thread`) means that work as well. False: this is a message
    /// like any other.
    async fn command_beside(&self, msg: &Inbound, in_thread: bool) -> bool {
        let (Some(command), Some(own)) = (about_a_topic(&msg.text), msg.session_key.clone()) else { return false };
        let (_, bot) = self.bot();
        let choose = say!(
            "To choose one, write in its thread: @{bot} {command}",
            "Muốn chọn việc nào, bạn viết vào đúng luồng (thread) của việc đó: @{bot} {command}"
        );
        let beside = Beside {
            command,
            text: &msg.text,
            who: &msg.sender_id,
            group: format!("mattermost:{}", msg.chat_id),
            own,
            pointed: None,
            below: in_thread,
            names: self.users.lock().unwrap().iter().filter_map(|(id, user)| Some((id.clone(), user["username"].as_str()?.to_string()))).collect(),
            choose,
        };
        beside.run(&self.ctx, self, Target { chat_id: msg.chat_id.clone(), meta: msg.meta.clone() }).await
    }

    /// Interactive-message selections (Python `_handle_action_event`).
    async fn on_action(self: Arc<Self>, data: Value) {
        let sender = data["user_id"].as_str().unwrap_or("").to_string();
        let channel_id = data["channel_id"].as_str().unwrap_or("").to_string();
        let value = data["context"]["selected_option"].as_str().unwrap_or("").to_string();
        if sender.is_empty() || channel_id.is_empty() || value.is_empty() {
            return;
        }
        let (ctype, team) = self.channel_info(&channel_id).await;
        if !self.cfg.team_id.is_empty() && ctype != "dm" && team != self.cfg.team_id {
            return;
        }
        let pre_auth = if ctype == "dm" {
            if !self.cfg.dm_enabled {
                return;
            }
            self.cfg.dm_policy == "allowlist" && self.match_sender(&sender, &self.cfg.dm_allow).await
        } else {
            if self.cfg.group_policy == "allowlist" && !self.cfg.group_allow.contains(&channel_id) {
                return;
            }
            self.cfg.group_policy == "allowlist"
        };
        let msg = Inbound {
            sender_id: sender,
            chat_id: channel_id,
            text: value,
            // Never answer a button press with a pairing code.
            is_dm: false,
            meta: json!({ "channel_type": ctype }),
            ..Default::default()
        };
        self.deliver(msg, pre_auth).await;
    }

    async fn deliver(self: Arc<Self>, mut msg: Inbound, pre_auth: bool) {
        // The driver's own lists (dm.allowFrom, username/email match,
        // allowlisted channel) let the sender in; otherwise core checks.
        if pre_auth {
            msg.authorized = Some(true);
        }
        let ctx = self.ctx.clone();
        let ch: Arc<dyn Channel> = self;
        ctx.receive(ch, msg).await;
    }

    async fn with_thread_context(&self, text: String, channel_id: &str, root_id: &str, post_id: &str) -> String {
        if !self.thread_context_done.lock().unwrap().insert(format!("{channel_id}:{root_id}")) {
            return text;
        }
        let path = format!("/posts/{}/thread?perPage={}", urlencoding::encode(root_id), self.cfg.thread_context_limit + 1);
        let data = match self.get(&path).await {
            Ok(d) => d,
            Err(e) => {
                eprintln!("mattermost: thread context unavailable for {root_id}: {e}");
                return text;
            }
        };
        let mut posts: Vec<&Value> = data["posts"].as_object().map(|m| m.values().collect()).unwrap_or_default();
        posts.retain(|p| p["id"].as_str() != Some(post_id));
        posts.sort_by_key(|p| p["create_at"].as_i64().unwrap_or(0));
        let skip = posts.len().saturating_sub(self.cfg.thread_context_limit);
        let (bot_id, _) = self.bot();
        let mut lines = Vec::new();
        for p in posts.into_iter().skip(skip) {
            let msg = p["message"].as_str().unwrap_or("").trim();
            if msg.is_empty() {
                continue;
            }
            let uid = p["user_id"].as_str().unwrap_or("unknown");
            let label = if uid == bot_id {
                "bot".to_string()
            } else {
                self.username(uid).await.map(|n| format!("@{n}")).unwrap_or_else(|| format!("<{uid}>"))
            };
            let msg: String = if msg.chars().count() > 500 { msg.chars().take(500).collect::<String>() + "…" } else { msg.to_string() };
            lines.push(format!("- {label}: {msg}"));
        }
        format_thread_context(&lines, &text)
    }

    // -- WebSocket -------------------------------------------------------------

    async fn ws_session(self: &Arc<Self>, stop: &mut Stop, resume: &mut Option<(String, i64)>, attempt: &mut u32) -> Result<(), String> {
        let mut url = ws_url(&self.cfg.server);
        if let Some((cid, seq)) = resume.as_ref() {
            url = format!("{url}?connection_id={}&sequence_number={}", urlencoding::encode(cid), seq + 1);
        }
        let mut req = url.as_str().into_client_request().map_err(|e| format!("bad websocket URL: {e}"))?;
        let auth = format!("Bearer {}", self.cfg.token).parse().map_err(|_| "the token contains invalid characters".to_string())?;
        req.headers_mut().insert("Authorization", auth);
        let (ws, _) = tokio::time::timeout(Duration::from_secs(30), tokio_tungstenite::connect_async(req))
            .await
            .map_err(|_| "websocket connect timed out".to_string())?
            .map_err(|e| format!("websocket: {e}"))?;
        let (mut tx, mut rx) = ws.split();
        let challenge = json!({ "seq": 1, "action": "authentication_challenge", "data": { "token": self.cfg.token } });
        tx.send(WsMsg::text(challenge.to_string())).await.map_err(|e| e.to_string())?;
        // The server reads in order: its answer says that it took the token, too.
        if resume.is_some() {
            tx.send(WsMsg::Ping(Default::default())).await.map_err(|e| e.to_string())?;
        }
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        let mut last_seen = Instant::now();
        loop {
            tokio::select! {
                _ = stop.wait() => {
                    let _ = tx.send(WsMsg::Close(None)).await;
                    return Ok(());
                }
                _ = ping.tick() => {
                    if last_seen.elapsed() > SILENCE_LIMIT {
                        return Err("no data from the server for 60 s".into());
                    }
                    tx.send(WsMsg::Ping(Default::default())).await.map_err(|e| e.to_string())?;
                }
                m = rx.next() => {
                    let m = match m {
                        Some(Ok(m)) => m,
                        Some(Err(e)) => return Err(format!("websocket: {e}")),
                        None => return Err("websocket closed".into()),
                    };
                    last_seen = Instant::now();
                    match m {
                        WsMsg::Text(t) => {
                            let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else { continue };
                            self.on_ws_message(v, resume, attempt)?;
                        }
                        WsMsg::Pong(_) => self.goes_on(resume, attempt),
                        WsMsg::Close(_) => return Err("websocket closed by the server".into()),
                        _ => {}
                    }
                }
            }
        }
    }

    /// The server says `hello` only to a new session. One it has taken up again
    /// is connected with the first thing that comes back on it. (That the socket
    /// opened says nothing yet: a proxy opens one as well.)
    fn goes_on(&self, resume: &Option<(String, i64)>, attempt: &mut u32) {
        if resume.is_some() && *attempt > 0 {
            *attempt = 0;
            self.ctx.set_connected(Some(format!("bot @{}", self.bot().1)));
        }
    }

    fn on_ws_message(self: &Arc<Self>, v: Value, resume: &mut Option<(String, i64)>, attempt: &mut u32) -> Result<(), String> {
        if v["seq_reply"].as_i64() == Some(1) && v["status"].as_str() == Some("FAIL") {
            return Err(format!("websocket authentication failed: {}", v["error"]));
        }
        let event = v["event"].as_str();
        if event.is_some_and(|e| e != "hello") || v["status"].as_str() == Some("OK") {
            self.goes_on(resume, attempt);
        }
        let Some(event) = event else { return Ok(()) };
        let seq = v["seq"].as_i64().unwrap_or(0);
        if event == "hello" {
            let cid = v["data"]["connection_id"].as_str().unwrap_or("").to_string();
            *resume = (!cid.is_empty()).then_some((cid, seq));
            *attempt = 0;
            self.ctx.set_connected(Some(format!("bot @{}", self.bot().1)));
            return Ok(());
        }
        if let Some((_, last)) = resume.as_mut() {
            *last = seq;
        }
        let data = v["data"].clone();
        match event {
            "posted" => {
                let chat = data["post"].as_str().and_then(|p| serde_json::from_str::<Value>(p).ok()).and_then(|p| p["channel_id"].as_str().map(str::to_string));
                let me = self.clone();
                self.enqueue(&chat.unwrap_or_default(), me.on_posted(data, v["broadcast"].clone()));
            }
            "action" => {
                let chat = data["channel_id"].as_str().unwrap_or("").to_string();
                let me = self.clone();
                self.enqueue(&chat, me.on_action(data));
            }
            "post_deleted" => {
                let post: Value = data["post"].as_str().and_then(|p| serde_json::from_str(p).ok()).unwrap_or(Value::Null);
                if let Some(id) = post["id"].as_str() {
                    self.streams.lock().unwrap().retain(|_, posts| !posts.iter().any(|(p, _)| p == id));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

async fn parse_response(resp: reqwest::Response) -> Result<Value, SendError> {
    let status = resp.status().as_u16();
    let header_secs = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok());
    let retry_after = header_secs("retry-after").or_else(|| header_secs("x-ratelimit-reset")).map(Duration::from_secs);
    let text = resp.text().await.unwrap_or_default();
    if status >= 400 {
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| text.chars().take(200).collect());
        let mut e = SendError::from_status(status, format!("Mattermost HTTP {status}: {detail}"));
        if status == 429 {
            e.retry_after = retry_after;
        }
        return Err(e);
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn stream_key(target: &Target, stream_id: &str) -> String {
    format!("{}\0{stream_id}", target.chat_id)
}

#[async_trait]
impl Channel for Mattermost {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut attempt = 0u32;
        loop {
            match self.whoami().await {
                Ok(me) => {
                    *self.bot.lock().unwrap() = me;
                    break;
                }
                Err(e) if !e.retryable => return Err(format!("Mattermost rejected the bot token: {}", e.message)),
                Err(e) => {
                    self.ctx.set_reconnecting(&e.message);
                    if !stop.sleep(util::backoff(attempt)).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        }
        let mut resume = None;
        attempt = 0;
        loop {
            match self.ws_session(&mut stop, &mut resume, &mut attempt).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if stop.is_set() {
                        return Ok(());
                    }
                    eprintln!("mattermost: {e} (reconnecting)");
                    self.ctx.set_reconnecting(&e);
                    if !stop.sleep(util::backoff(attempt).min(Duration::from_secs(30))).await {
                        return Ok(());
                    }
                    attempt += 1;
                }
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let chat = &msg.target.chat_id;
        let (mut file_ids, mut left_out) = (Vec::new(), Vec::new());
        for p in &msg.media {
            match self.upload_surely(chat, p).await {
                Ok(id) => file_ids.push(id),
                Err(e) => left_out.push((p.as_path(), e.message)),
            }
        }
        let text = buttons_as_text(&msg.text, &msg.buttons);
        if text.trim().is_empty() && file_ids.is_empty() {
            return if left_out.is_empty() { Ok(()) } else { Err(SendError::without_files(&left_out, false)) };
        }
        let text = if text.trim().is_empty() { " ".to_string() } else { text };
        let root = self.root_of(&msg.target);
        for (i, chunk) in split_message(&text, MAX_MESSAGE_LEN, false).iter().enumerate() {
            self.create_post(chat, chunk, root, if i == 0 { &file_ids } else { &[] }).await?;
        }
        if left_out.is_empty() { Ok(()) } else { Err(SendError::without_files(&left_out, true)) }
    }

    /// In a channel an answer stands in a thread. That is a chat of its own, which
    /// brings along what it answers (`with_thread_context`). (Buttons are words
    /// here: no click comes back to the channel itself.)
    async fn chat_of(&self, to: &str, _buttons: bool) -> Option<String> {
        (!self.cfg.reply_in_thread || self.channel_info(to).await.0 == "dm").then(|| to.to_string())
    }

    fn streaming(&self) -> bool {
        self.cfg.streaming
    }

    async fn stream_update(&self, target: &Target, stream_id: &str, text: &str, done: bool) -> Result<(), SendError> {
        let key = stream_key(target, stream_id);
        let chunks = split_message(text, MAX_MESSAGE_LEN, false);
        let root = self.root_of(target);
        for (i, chunk) in chunks.iter().enumerate() {
            let shown = self.streams.lock().unwrap().get(&key).and_then(|p| p.get(i).cloned());
            match shown {
                Some((_, old)) if &old == chunk => {}
                Some((id, _)) => {
                    let path = format!("/posts/{}/patch", urlencoding::encode(&id));
                    let change = || self.api(Method::PUT, &path, Some(json!({ "message": chunk })));
                    // The last change has to arrive, one in between has not.
                    if done { util::patiently(change).await? } else { change().await? };
                    if let Some(p) = self.streams.lock().unwrap().get_mut(&key).and_then(|p| p.get_mut(i)) {
                        p.1 = chunk.clone();
                    }
                }
                None => {
                    let id = util::patiently(|| self.create_post(&target.chat_id, chunk, root, &[])).await?;
                    self.streams.lock().unwrap().entry(key.clone()).or_default().push((id, chunk.clone()));
                }
            }
        }
        if done {
            let extra: Vec<(String, String)> = self.streams.lock().unwrap().remove(&key).unwrap_or_default().into_iter().skip(chunks.len()).collect();
            for (id, _) in extra {
                let _ = self.api(Method::DELETE, &format!("/posts/{}", urlencoding::encode(&id)), None).await;
            }
        }
        Ok(())
    }

    async fn stream_discard(&self, target: &Target, stream_id: &str) {
        let posts = self.streams.lock().unwrap().remove(&stream_key(target, stream_id)).unwrap_or_default();
        for (id, _) in posts {
            let _ = self.api(Method::DELETE, &format!("/posts/{}", urlencoding::encode(&id)), None).await;
        }
    }

    async fn turn_started(&self, target: &Target) {
        let Some(post) = target.meta_str("post_id") else { return };
        let own = self.marks.lock().unwrap().begins(post);
        if own {
            self.react(post, &self.cfg.react_emoji, true).await;
        }
    }

    async fn turn_finished(&self, target: &Target) {
        let Some(post) = target.meta_str("post_id") else { return };
        let mark = self.marks.lock().unwrap().0.remove(post);
        // (Not known: the turn began under the driver before this one, which marked it.)
        if matches!(mark, None | Some(Mark::Works(true))) {
            self.react(post, &self.cfg.react_emoji, false).await;
            self.react(post, &self.cfg.done_emoji, true).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(group: &str, thread: &str, allow: &[&str]) -> Cfg {
        Cfg {
            server: "https://mm.example".into(),
            token: "t".into(),
            team_id: String::new(),
            match_mode: "id".into(),
            allow_from: vec![],
            group_policy: group.into(),
            thread_policy: thread.into(),
            group_allow: allow.iter().map(|s| s.to_string()).collect(),
            reply_in_thread: true,
            thread_context: true,
            thread_context_limit: 20,
            streaming: true,
            react_emoji: "eyes".into(),
            done_emoji: "white_check_mark".into(),
            dm_enabled: true,
            dm_policy: "open".into(),
            dm_allow: vec![],
            max_media_bytes: 1 << 20,
        }
    }

    /// A command, and a post that was read by a turn it did not begin, are the newest of
    /// their chat when a job says something there the next morning: it marks nothing.
    #[test]
    fn only_a_new_post_is_marked() {
        let (mut marks, now) = (Marks::default(), Instant::now());
        marks.came("p1", now);
        marks.came("p2", now);
        assert!(marks.begins("p1") && marks.0.remove("p1") == Some(Mark::Works(true)));
        assert!(marks.begins("p2"), "it had to wait for the end of the first");
        assert!(!marks.begins("p0"), "of last week");
        let Some(yesterday) = now.checked_sub(OWN_TURN) else { return };
        marks.came("p3", yesterday);
        assert!(!marks.begins("p3"));
        // What is old goes when the next one comes, but not what a turn is still about.
        marks.came("p4", yesterday);
        marks.came("p5", now);
        assert_eq!((marks.0.get("p3"), marks.0.contains_key("p4"), marks.0.len()), (Some(&Mark::Works(false)), false, 4));
    }

    /// The server sends no `hello` when it takes up a session again (`web_hub.go`:
    /// only for `reuseCount == 0`).
    #[tokio::test]
    async fn a_session_that_goes_on_counts_as_connected() {
        use punibot_core::channels::ChannelState;
        let root = std::env::temp_dir().join(format!("puni-mm-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = punibot_core::config::Config::default();
        let state = punibot_core::state::AppState::new(cfg.clone(), punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let section = json!({ "serverUrl": "http://127.0.0.1:9", "token": "t" }).as_object().unwrap().clone();
        let ctx = ChannelContext::new(state, "mattermost", section, &cfg);
        let mm = Arc::new(Mattermost::new(ctx.clone()).unwrap());
        let (mut resume, mut attempt) = (None, 0u32);
        let hello = json!({ "event": "hello", "seq": 0, "data": { "connection_id": "c1" } });
        // A new session is connected with its `hello`, and with nothing before it.
        ctx.set_reconnecting("not there yet");
        attempt += 1;
        mm.on_ws_message(json!({ "status": "OK", "seq_reply": 1 }), &mut resume, &mut attempt).unwrap();
        assert_eq!((ctx.status().state, attempt), (ChannelState::Starting, 1));
        mm.on_ws_message(hello, &mut resume, &mut attempt).unwrap();
        assert_eq!((ctx.status().state, attempt), (ChannelState::Running, 0));

        for first in [json!({ "status": "OK", "seq_reply": 1 }), json!({ "event": "typing", "seq": 1, "data": {} })] {
            // The connection breaks: what `run` does.
            ctx.set_reconnecting("websocket closed");
            attempt += 1;
            mm.on_ws_message(first, &mut resume, &mut attempt).unwrap();
            assert_eq!((ctx.status().state, ctx.status().error, attempt), (ChannelState::Running, None, 0));
        }
        assert_eq!(resume, Some(("c1".to_string(), 1)));
        // A token that is refused is no sign of life.
        ctx.set_reconnecting("websocket closed");
        attempt += 1;
        assert!(mm.on_ws_message(json!({ "status": "FAIL", "seq_reply": 1, "error": {} }), &mut resume, &mut attempt).is_err());
        assert_eq!((ctx.status().state, attempt), (ChannelState::Starting, 1));
    }

    #[test]
    fn ws_url_follows_scheme() {
        assert_eq!(ws_url("https://mm.example"), "wss://mm.example/api/v4/websocket");
        assert_eq!(ws_url("http://127.0.0.1:8065"), "ws://127.0.0.1:8065/api/v4/websocket");
    }

    #[test]
    fn mention_is_exact() {
        assert!(is_mentioned("@punibot hi", "punibot"));
        assert!(is_mentioned("hey @PuniBot.", "punibot"));
        assert!(!is_mentioned("@punibotx hi", "punibot"));
        assert!(!is_mentioned("mail a@punibot", "punibot"));
        assert!(!is_mentioned("@@punibot", "punibot"));
        assert!(!is_mentioned("@punibot hi", ""));
    }

    #[test]
    fn mention_is_stripped() {
        assert_eq!(strip_mention("@punibot  what time is it?", "punibot"), "what time is it?");
        assert_eq!(strip_mention("hi @punibot, ok", "punibot"), "hi , ok");
        assert_eq!(strip_mention("no mention", "punibot"), "no mention");
    }

    /// These texts are as long in lower case as they are, with the mention at
    /// another place in between. `on_posted` cuts it out of every message, a
    /// stranger's too, and a panic there ends the release build.
    #[test]
    fn letters_that_change_their_length_leave_the_mention_where_it_is() {
        for (text, name, rest) in [("İ @punibot，ẞ", "punibot", "İ ，ẞ"), ("ẞ—@bot İ", "bot", "ẞ—İ"), ("İ @bot，ẞ", "bot", "İ ，ẞ")] {
            assert_eq!(text.len(), text.to_lowercase().len());
            assert!(is_mentioned(text, name));
            assert_eq!(strip_mention(text, name), rest);
        }
        // Where only one of them stands the name counts in any case as well.
        assert_eq!(strip_mention("İyi günler @PuniBot, nasılsın?", "punibot"), "İyi günler , nasılsın?");
        assert_eq!(strip_mention("GROẞ @BOT hi", "bot"), "GROẞ hi");
        let c = cfg("mention", "mention", &[]);
        assert!(should_respond(&c, "İyi günler @PuniBot", "c1", false, "punibot"));
        // They are letters: glued to the name they make it another one.
        for text in ["İ@bot", "ẞ@bot", "@botİ", "@botẞ", "@bot\u{212a}", "@bot@bot", "@@bot"] {
            assert!(!is_mentioned(text, "bot"), "{text}");
        }
    }

    #[test]
    fn a_name_is_read_letter_by_letter() {
        // The Kelvin sign is a k of three bytes, a dotted I is no plain one.
        assert_eq!(mention_spans("@\u{212a}im hi", "kim"), [(0, 6)]);
        assert_eq!(strip_mention("@\u{212a}im hi", "kim"), "hi");
        for text in ["@KİM hi", "@k hi", "@ki", "@"] {
            assert!(!is_mentioned(text, "kim"), "{text}");
        }
        assert!(!is_mentioned("@haİ hi", "hai"));
        assert_eq!(strip_mention("@Puni.Bot-2_x: hi", "puni.bot-2_x"), ": hi");
        // At both ends, twice, beside an emoji and beside combining marks.
        assert_eq!(strip_mention("@bot", "bot"), "");
        assert_eq!(strip_mention("ẞ @bot", "bot"), "ẞ");
        assert_eq!(mention_spans("@bot İ @BOT ẞ", "bot"), [(0, 4), (8, 12)]);
        assert_eq!(strip_mention("@bot İ @BOT ẞ", "bot"), "İ ẞ");
        assert_eq!(strip_mention("👍@bot👍", "bot"), "👍👍");
        assert_eq!(mention_spans("e\u{301} @bot\u{301}", "bot"), [(4, 8)]);
        assert_eq!(strip_mention("CẢM ƠN @Bot, mấy giờ rồi?", "bot"), "CẢM ƠN , mấy giờ rồi?");
        // Nobody is called nothing (the bot's name is not known yet).
        assert!(mention_spans("İ @ ẞ @bot", "").is_empty());
        assert_eq!(strip_mention(" İ @ ẞ ", ""), "İ @ ẞ");
    }

    #[test]
    fn no_letters_around_a_mention_break_the_cut() {
        let odd = [
            "", " ", "a", "_", "@", "@bot", "@KIM ", "İ", "ı", "ẞ", "ß", "\u{212a}", "\u{212b}", "Σ", "ŉ", "Ậ", "\u{10400}", "\u{301}", "\u{307}", "，", "—", "\u{3000}", "\u{a0}", "👍", "\u{fe0f}", "\u{200d}", "\0",
        ];
        for name in ["bot", "kim"] {
            let (first, others) = name.split_at(1);
            for a in odd {
                for b in odd {
                    for c in odd {
                        for text in [format!("{a}{b}@{name}{c}"), format!("{a}@{name}{b}{c}"), format!("{a}@{first}{b}{others}{c}")] {
                            let spans = mention_spans(&text, name);
                            let mut last = 0;
                            for &(s, e) in &spans {
                                assert!(s >= last && text.is_char_boundary(s) && text.is_char_boundary(e), "{text:?} {spans:?}");
                                assert_eq!(text[s..e].to_lowercase(), format!("@{name}"), "{text:?}");
                                last = e;
                            }
                            strip_mention(&text, name);
                        }
                        // The mention in the middle counts when it stands free.
                        let (before, text) = (format!("{a}{b}"), format!("{a}{b}@{name}{c}"));
                        let free = |c: Option<char>| !c.is_some_and(|c| c == '@' || is_word(c));
                        let here = (before.len(), before.len() + 1 + name.len());
                        assert_eq!(mention_spans(&text, name).contains(&here), free(before.chars().next_back()) && free(c.chars().next()), "{text:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn channel_policies() {
        let c = cfg("mention", "mention", &[]);
        assert!(!should_respond(&c, "hello", "c1", false, "bot"));
        assert!(should_respond(&c, "@bot hello", "c1", false, "bot"));
        let c = cfg("mention", "open", &[]);
        assert!(should_respond(&c, "reply in thread", "c1", true, "bot"));
        assert!(!should_respond(&c, "top level", "c1", false, "bot"));
        let c = cfg("open", "open", &[]);
        assert!(should_respond(&c, "anything", "c1", false, "bot"));
        let c = cfg("allowlist", "open", &["c1"]);
        assert!(should_respond(&c, "x", "c1", false, "bot"));
        assert!(should_respond(&c, "x", "c1", true, "bot"));
        assert!(!should_respond(&c, "x", "c2", true, "bot"));
        let c = cfg("open", "allowlist", &["c1"]);
        assert!(!should_respond(&c, "x", "c2", true, "bot"));
        assert!(should_respond(&c, "x", "c2", false, "bot"));
    }

    #[test]
    fn thread_context_wraps_the_message() {
        assert_eq!(format_thread_context(&[], "hi"), "hi");
        let t = format_thread_context(&["- @ann: first".into()], "hi");
        assert!(t.starts_with("Mattermost thread context before this mention:\n- @ann: first"));
        assert!(t.ends_with("Current message:\nhi"));
        // A task stays a command, with what it speaks of behind it.
        let t = format_thread_context(&["- @ann: first".into()], "/goal do what she says");
        assert_eq!(t, "/goal do what she says\n\nMattermost thread context before this mention:\n- @ann: first");
        for text in ["/var/log/app.log is full", "/tomtat this"] {
            assert!(format_thread_context(&["- @ann: first".into()], text).ends_with(&format!("Current message:\n{text}")));
        }
    }

    #[test]
    fn channel_types() {
        assert_eq!(channel_type("D"), "dm");
        assert_eq!(channel_type("G"), "group");
        assert_eq!(channel_type("O"), "public");
        assert_eq!(channel_type("?"), "public");
    }

    #[test]
    fn buttons_become_text() {
        assert_eq!(buttons_as_text("Pick", &[vec!["A".into(), "B".into()]]), "Pick\n\n[A] [B]");
        assert_eq!(buttons_as_text("Pick", &[]), "Pick");
    }
}
