//! Model calls: OpenAI Chat Completions, OpenAI Responses, Anthropic Messages
//! and AWS Bedrock Converse, all streamed. Ported from `nanobot/providers/`.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

use crate::config::ResolvedModelRuntime;
pub use crate::model_errors::{ErrorKind, ProviderError};
use crate::registry::{find_provider_spec, model_slug, ProviderSpec};
use crate::stream_text::LoopWatch;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// Provider data that must come back with the call (Gemini's `extra_content`
    /// thought signature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct LlmUsage {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
}

impl LlmUsage {
    pub fn is_empty(&self) -> bool {
        self.prompt_tokens == 0 && self.completion_tokens == 0
    }

    pub fn add(&mut self, o: &LlmUsage) {
        self.prompt_tokens += o.prompt_tokens;
        self.completion_tokens += o.completion_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
    }
}

#[derive(Debug, Clone)]
pub enum StreamChunk {
    TextDelta(String),
    ReasoningDelta(String),
    /// Text streamed so far is being discarded (the call is retried).
    Reset,
    /// A short status line about retries or fallback, shown to the user.
    Notice(String),
}

#[derive(Debug, Clone, Default)]
pub struct LlmResponse {
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: LlmUsage,
    /// Normalized stop reason: "stop", "length", "tool_calls", "refusal", "loop"
    /// (we ended it, since it only repeated itself) or "" when unknown.
    pub finish_reason: String,
    /// Data the next call of this turn must send back with the assistant
    /// message: `{"thinking_blocks": [...]}` (Anthropic),
    /// `{"reasoning_items": [...]}` (Responses, encrypted reasoning) or
    /// `{"reasoning_details": [...]}` (OpenRouter).
    pub replay: Option<Value>,
    /// The stream ended without saying that the reply is complete.
    pub cut: bool,
    /// The stream ended in order, but nobody said why the reply did. Relays
    /// close it like that also when their own server broke off: from a server
    /// that else gives a reason it is `cut` (`runner` knows which one does).
    pub no_reason: bool,
    /// The server said itself that it broke the reply off (`cut` is set too).
    pub broken: bool,
    /// The model made a call, but it arrived as markup nobody can read: nothing
    /// was run ([`crate::sieve::Sieve::settle`]; `runner` asks again).
    pub leaked: bool,
    /// With `leaked`: the call may also be shown only.
    pub unclear: Option<Unclear>,
    /// Used up by attempts that were thrown away and by asking for the rest of
    /// a cut reply. Paid for, but no measure of the conversation's size.
    pub spent: LlmUsage,
    /// Used up by models before this one in the chain, by their place in it.
    pub others: Vec<(usize, LlmUsage)>,
    /// It breaks off in the middle: why the rest could not be fetched.
    pub broke_off: Option<ProviderError>,
}

/// A reply with markup of a call that may be meant or only shown. Nothing of it
/// is run; it is an answer when asking again brings nothing clearer.
#[derive(Debug, Clone, Default)]
pub struct Unclear {
    /// The whole answer as it was written.
    pub text: String,
    /// The end of it that is not on the screen.
    pub rest: String,
}

impl LlmResponse {
    /// The assistant message to append to the conversation for the next call.
    pub fn assistant_message(&self) -> Value {
        let mut m = json!({ "role": "assistant", "content": self.content });
        if !self.tool_calls.is_empty() {
            m["tool_calls"] = Value::Array(
                self.tool_calls
                    .iter()
                    .map(|tc| {
                        let mut v = json!({ "id": tc.id, "type": "function", "function": { "name": tc.name, "arguments": tc.arguments } });
                        if let Some(extra) = &tc.extra {
                            v["extra_content"] = extra.clone();
                        }
                        v
                    })
                    .collect(),
            );
        }
        if !self.reasoning.is_empty() {
            m["reasoning_content"] = json!(self.reasoning);
        }
        if let Some(Value::Object(r)) = &self.replay {
            for (k, v) in r {
                m[k] = v.clone();
            }
        }
        m
    }
}

/// How long a stream may be silent before the request is given up. Thinking
/// models say nothing for minutes, and a local server reads a long prompt
/// before its first word. DeepSeek keeps a request waiting for up to ten
/// minutes when it is busy; it sends comments meanwhile, but a relay in between
/// may swallow them, or collect a whole call before it passes it on.
pub(crate) fn stream_idle_timeout(rt: &ResolvedModelRuntime) -> Duration {
    let behind_relay = model_slug(&rt.model).contains("deepseek") && !rt.api_base.contains("://api.deepseek.com");
    patience(if behind_relay || crate::model_limits::is_local(rt) { 900 } else { 300 })
}

/// How long the headers of a reply are waited for. A relay that does not stream
/// sends them only when the whole answer is ready, and a local server only when
/// it has read the prompt: without a graphics card that can take most of an hour.
pub(crate) fn headers_timeout(rt: &ResolvedModelRuntime) -> Duration {
    patience(if crate::model_limits::is_local(rt) { 3600 } else { 900 })
}

/// `usual` seconds, unless the user has set how long to wait.
fn patience(usual: u64) -> Duration {
    Duration::from_secs(std::env::var("PUNIBOT_STREAM_IDLE_TIMEOUT_S").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(usual).clamp(1, 3600))
}

/// After this much silence the user hears that the model is still waited for.
const SILENCE: Duration = Duration::from_secs(120);
/// What may still come after the last word of a reply: how much was used.
const AFTER_END: Duration = Duration::from_secs(60);
/// How long a stream may hold nothing but comments: a gateway sends them for as
/// long as a model thinks that does not show its thoughts.
const ONLY_COMMENTS: Duration = Duration::from_secs(3600);

/// Waits for `next`; when that takes longer than `silence`, tells the user once.
async fn with_word<T>(next: impl std::future::Future<Output = T>, silence: Duration, told: &mut bool, tell: &mpsc::UnboundedSender<StreamChunk>) -> T {
    let mut next = std::pin::pin!(next);
    if !*told {
        tokio::select! {
            biased;
            r = &mut next => return r,
            _ = tokio::time::sleep(silence) => {}
        }
        *told = true;
        let minutes = silence.as_secs().div_ceil(60);
        let _ = tell.send(StreamChunk::Notice(say!("The model has been silent for {minutes} minutes; still waiting (Stop ends it)", "Model im lặng đã {minutes} phút; vẫn đang chờ (bấm Dừng để thôi)")));
    }
    next.await
}

/// A failed connection in words: the causes behind reqwest's "error sending
/// request", without the address (it may hold a key).
pub(crate) fn net_error(e: reqwest::Error) -> ProviderError {
    let kind = if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::Network };
    let e = e.without_url();
    let mut s = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    if s.contains("UnknownIssuer") {
        s.push_str(" (an antivirus or a proxy puts its own certificate in front of the server's: exclude PUNI.exe from its HTTPS scanning)");
    }
    ProviderError::new(kind, format!("Network error: {s}"))
}

/// The shared client, or a new one that goes through the provider's proxy.
pub fn client_for(http: &reqwest::Client, proxy: Option<&str>) -> Result<reqwest::Client, ProviderError> {
    let Some(url) = proxy.filter(|p| !p.trim().is_empty()) else { return Ok(http.clone()) };
    let p = reqwest::Proxy::all(url).map_err(|e| ProviderError::new(ErrorKind::Other, format!("Invalid proxy URL: {e}")))?;
    reqwest::Client::builder()
        .proxy(p)
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| ProviderError::new(ErrorKind::Other, format!("Proxy client error: {e}")))
}

pub async fn chat_completion_stream(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, String> {
    stream_chat(http, runtime, system_prompt, messages, tools, chunk_tx, cancel_rx).await.map_err(|e| e.message)
}

/// Streams one model call. Like [`chat_completion_stream`] but with a typed error.
pub async fn stream_chat(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    let spec = find_provider_spec(&runtime.provider_name);
    if runtime.backend == "gemini_web" {
        // Cookies, not a key; its own session, uploads and tool bridge.
        let mut cancel_rx = cancel_rx;
        return crate::gemini_web::stream(http, runtime, system_prompt, messages, tools, chunk_tx, &mut cancel_rx).await;
    }
    // Nobody has said where this provider is: neither its key nor the chat goes anywhere.
    // (Nor does a chat for which no model is left.)
    if let Some(why) = crate::config::cannot_ask(runtime) {
        return Err(ProviderError::new(ErrorKind::NoApiKey, why));
    }
    let keyless = spec.is_some_and(|s| s.is_local || s.is_direct || s.is_oauth) || spec.is_none();
    if runtime.api_key.is_empty() && !keyless {
        return Err(ProviderError::new(
            ErrorKind::NoApiKey,
            format!(
                "No API key configured for provider '{}'. Open Settings -> Providers to add your API key.",
                runtime.provider_name
            ),
        ));
    }
    let http = client_for(http, runtime.proxy.as_deref())?;
    let mut cancel_rx = cancel_rx;
    let refused = crate::model_limits::refused(runtime);
    let mut shaped: Vec<Value> = messages.to_vec();
    if runtime.supports_images == Some(false) || refused.contains("images") {
        shaped = shaped.iter().map(strip_images).collect();
    }
    let mut tools = tools;
    if refused.contains("tools") {
        // The model takes no tools: earlier tool work stays readable as text.
        shaped = tools_as_text(&shaped);
        tools = &[];
    }
    let messages = &shaped[..];

    match runtime.backend.as_str() {
        "bedrock" => return crate::bedrock::stream(&http, runtime, system_prompt, messages, tools, chunk_tx, &mut cancel_rx).await,
        "github_copilot" | "openai_codex" | "xai_grok" | "chatgpt" | "aizen" => {
            let mut rt = crate::oauth::prepare_runtime(&http, runtime).await?;
            crate::oauth::announce_pictures(&mut rt, messages);
            let first = Box::pin(dispatch(&http, &rt, spec, system_prompt, messages, tools, chunk_tx.clone(), &mut cancel_rx)).await;
            return match first {
                // A token that expired early or was revoked: refresh once and retry.
                Err(e) if e.status == Some(401) && runtime.backend != "aizen" => {
                    let _ = chunk_tx.send(StreamChunk::Notice("Sign-in token was refused; refreshing it and retrying".into()));
                    let mut rt = crate::oauth::prepare_runtime_with(&http, runtime, true).await?;
                    crate::oauth::announce_pictures(&mut rt, messages);
                    Box::pin(dispatch(&http, &rt, spec, system_prompt, messages, tools, chunk_tx, &mut cancel_rx)).await.map_err(explain_plan_error)
                }
                other => other.map_err(explain_plan_error),
            };
        }
        _ => {}
    }
    dispatch(&http, runtime, spec, system_prompt, messages, tools, chunk_tx, &mut cancel_rx).await
}

/// Subscription limits are not worth retrying: say what happened instead.
fn explain_plan_error(mut e: ProviderError) -> ProviderError {
    let body = if e.body.is_empty() { e.message.clone() } else { e.body.clone() };
    if let Some(text) = crate::oauth_chatgpt::explain_error(&body) {
        e.kind = if body.contains("_unavailable") {
            ErrorKind::Server
        } else if body.contains("usage_limit") {
            ErrorKind::Quota
        } else {
            ErrorKind::BadRequest
        };
        e.message = text;
    } else if body.contains("usage_limit_reached") {
        e.kind = ErrorKind::Quota;
        e.message = "The ChatGPT plan's Codex usage limit is reached.".into();
    }
    e
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    spec: Option<&'static ProviderSpec>,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    match runtime.api.as_str() {
        "anthropic_messages" => stream_anthropic(http, runtime, system_prompt, messages, tools, chunk_tx, cancel_rx).await,
        "responses" => {
            let res = stream_responses(http, runtime, spec, system_prompt, messages, tools, chunk_tx.clone(), cancel_rx).await;
            match res {
                // Endpoints without /responses: fall back to Chat Completions when allowed.
                Err(e) if runtime.chat_fallback && matches!(e.status, Some(404 | 405 | 501)) => {
                    let _ = chunk_tx.send(StreamChunk::Notice("Responses API not available here; using Chat Completions".into()));
                    stream_openai_compat(http, runtime, spec, system_prompt, messages, tools, chunk_tx, cancel_rx).await
                }
                r => r,
            }
        }
        _ => stream_openai_compat(http, runtime, spec, system_prompt, messages, tools, chunk_tx, cancel_rx).await,
    }
}

/// Replaces image blocks with a short note, for models without image input.
fn strip_images(m: &Value) -> Value {
    let Some(blocks) = m.get("content").and_then(Value::as_array) else { return m.clone() };
    if !blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("image_url")) {
        return m.clone();
    }
    let text: Vec<String> = blocks
        .iter()
        .map(|b| match b.get("type").and_then(Value::as_str) {
            Some("image_url") => "[image omitted: this model does not accept images]".to_string(),
            _ => b.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        })
        .collect();
    let mut out = m.clone();
    out["content"] = json!(text.join("\n"));
    out
}

/// The conversation for a model without tools: calls and results as plain text.
fn tools_as_text(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let text = m.get("content").and_then(Value::as_str).unwrap_or("");
            if m.get("role").and_then(Value::as_str) == Some("tool") {
                let name = m.get("name").and_then(Value::as_str).unwrap_or("tool");
                return json!({ "role": "user", "content": format!("[Result of {name}]\n{text}") });
            }
            let Some(calls) = m.get("tool_calls").and_then(Value::as_array) else { return m.clone() };
            let said: Vec<String> = calls
                .iter()
                .map(|c| format!("[Used {} {}]", c.pointer("/function/name").and_then(Value::as_str).unwrap_or(""), c.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("")))
                .collect();
            json!({ "role": "assistant", "content": format!("{text}\n{}", said.join("\n")).trim() })
        })
        .collect()
}

fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with(path) {
        base.to_string()
    } else {
        format!("{base}{path}")
    }
}

/// Resolves when the caller wants to stop. A caller that keeps no sender
/// cannot stop anything: then it never resolves.
pub(crate) async fn stopped(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The longest a reply may take in all. Stalls are caught by the idle timeout:
/// this is only the end of what goes on for ever, and a slow server needs more
/// than an hour for the longest honest reply.
const LONGEST_REPLY: Duration = Duration::from_secs(6 * 3600);
/// How long the text of an error is waited for: its status says the most.
const ERROR_TEXT: Duration = Duration::from_secs(20);

pub(crate) fn silent_for(idle: Duration) -> ProviderError {
    ProviderError::new(ErrorKind::Timeout, format!("The model sent nothing for {} seconds.", idle.as_secs()))
}

/// Sends the request, honouring cancellation, and turns HTTP errors into
/// [`ProviderError`]. A server that takes the request and then stays silent for
/// `idle` is given up like one that falls silent in the middle of a reply.
pub(crate) async fn send(req: reqwest::RequestBuilder, idle: Duration, chunk_tx: &mpsc::UnboundedSender<StreamChunk>, cancel_rx: &mut tokio::sync::watch::Receiver<bool>) -> Result<reqwest::Response, ProviderError> {
    let req = req.timeout(LONGEST_REPLY);
    let mut told = false;
    let resp = tokio::select! {
        r = with_word(tokio::time::timeout(idle, req.send()), SILENCE, &mut told, chunk_tx) => r.map_err(|_| silent_for(idle))?.map_err(net_error)?,
        _ = stopped(cancel_rx) => return Err(ProviderError::cancelled()),
    };
    if resp.status().is_success() { Ok(resp) } else { Err(error_answer(resp, ERROR_TEXT, cancel_rx).await) }
}

/// The error in an answer that is none, with its text when that comes `within`
/// this time.
async fn error_answer(resp: reqwest::Response, within: Duration, cancel_rx: &mut tokio::sync::watch::Receiver<bool>) -> ProviderError {
    let status = resp.status().as_u16();
    let after = crate::model_errors::wait_in_headers(resp.headers(), status);
    let text = tokio::select! {
        t = tokio::time::timeout(within, resp.text()) => t.ok().and_then(Result::ok).unwrap_or_default(),
        _ = stopped(cancel_rx) => return ProviderError::cancelled(),
    };
    ProviderError::from_status(status, after, &text)
}

/// Reads a server-sent-events body and calls `on_data(event, data)` for each
/// `data:` line. `on_data` returns `true` to stop reading. A server that
/// answers with plain JSON although a stream was asked for gets its whole
/// answer passed on as one piece. Returns whether the end was announced; when
/// `finished` was set by then, what goes wrong afterwards is no error: some
/// servers keep the connection open or break it after the last word. `idle`: how
/// long it may be silent, `comments`: how long it may send nothing else.
async fn read_sse(
    resp: reqwest::Response,
    idle: Duration,
    comments: Duration,
    finished: &AtomicBool,
    chunk_tx: &mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    mut on_data: impl FnMut(&str, &str) -> Result<bool, ProviderError>,
) -> Result<bool, ProviderError> {
    // Bytes, not text: a chunk may end in the middle of a character.
    let mut buf: Vec<u8> = Vec::new();
    let mut event = String::new();
    let mut json_body: Option<bool> = None;
    let mut stream = resp.bytes_stream();
    let mut line = |line: &[u8], event: &mut String| -> Result<bool, ProviderError> {
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        if line.is_empty() {
            event.clear();
        } else if let Some(e) = line.strip_prefix("event:") {
            *event = e.trim().to_string();
        } else if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            return Ok(data == "[DONE]" || on_data(event, data)?);
        } else if line.starts_with('{') {
            // A whole answer behind comments that kept the connection alive.
            return on_data(event, line);
        }
        Ok(false)
    };
    let mut told = false;
    // When the last piece of the reply came. Comments only keep the line open:
    // a busy DeepSeek sends them for minutes, a relay whose server hangs may do
    // so for ever.
    let mut fed = tokio::time::Instant::now();
    loop {
        let over = finished.load(Ordering::Relaxed);
        let (idle, comments) = if over { (idle.min(AFTER_END), AFTER_END) } else { (idle, comments) };
        let next = tokio::select! {
            chunk = with_word(tokio::time::timeout(idle, stream.next()), SILENCE, &mut told, chunk_tx) => match chunk {
                Ok(c) => c,
                Err(_) if over => return Ok(true),
                Err(_) => return Err(silent_for(idle)),
            },
            _ = stopped(cancel_rx) => return Err(ProviderError::cancelled()),
        };
        let Some(item) = next else {
            if json_body == Some(true) {
                let mut whole = b"data:".to_vec();
                whole.extend(buf.iter().map(|b| if matches!(b, b'\n' | b'\r') { b' ' } else { *b }));
                line(&whole, &mut event)?;
                return Ok(true);
            }
            // The last line may come without a line end.
            return line(&buf, &mut event);
        };
        match item {
            Ok(b) => buf.extend_from_slice(&b),
            Err(_) if over => return Ok(true),
            Err(e) => return Err(net_error(e)),
        }
        if json_body.is_none() {
            json_body = buf.iter().find(|b| !b.is_ascii_whitespace()).map(|b| *b == b'{');
        }
        if json_body == Some(true) {
            continue;
        }
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let rest = buf.split_off(pos + 1);
            let head = std::mem::replace(&mut buf, rest);
            if !head.starts_with(b":") && !head.trim_ascii().is_empty() {
                fed = tokio::time::Instant::now();
            }
            if line(&head, &mut event)? {
                return Ok(true);
            }
        }
        if fed.elapsed() > comments {
            return if over { Ok(true) } else { Err(silent_for(fed.elapsed())) };
        }
    }
}

fn apply_headers(mut req: reqwest::RequestBuilder, runtime: &ResolvedModelRuntime) -> reqwest::RequestBuilder {
    if !runtime.extra_query.is_empty() {
        req = req.query(&runtime.extra_query);
    }
    for (k, v) in &runtime.extra_headers {
        req = req.header(k, v);
    }
    req
}

fn merge_extra_body(body: &mut Value, runtime: &ResolvedModelRuntime) {
    if let Some(extra) = runtime.extra_body.clone().filter(Value::is_object) {
        crate::config::deep_merge(body, extra);
    }
}

// ---------------------------------------------------------------------------
// Reasoning controls shared by the OpenAI-style APIs.

const KIMI_THINKING: &[&str] = &["kimi-k2.5", "kimi-k2.6", "kimi-k2.7", "kimi-k2.7-code", "kimi-k2.7-code-highspeed", "k2.6-code-preview"];
const KIMI_ALWAYS_THINKING: &[&str] = &["kimi-k2.7-code", "kimi-k2.7-code-highspeed"];
const KIMI_SERVER_TEMPERATURE: &[&str] = &["kimi-k2.5", "kimi-k2.6"];
const KIMI_K3: &[&str] = &["kimi-k3", "kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"];
const MIMO_THINKING: &[&str] = &["mimo-v2.5-pro", "mimo-v2.5", "mimo-v2-pro", "mimo-v2-omni"];
const QWEN_THINKING: &[&str] = &["qwen3.7-max", "qwen3.7-plus", "qwen3.6-max-preview", "qwen3.6-plus", "qwen3.6-flash", "qwen3.5-plus", "qwen3.5-flash"];

fn model_thinking_style(slug: &str) -> &'static str {
    if KIMI_THINKING.contains(&slug) || MIMO_THINKING.contains(&slug) {
        "thinking_type"
    } else if QWEN_THINKING.contains(&slug) {
        "enable_thinking"
    } else {
        ""
    }
}

/// A DeepSeek model of the V4 class, by its name and not by who serves it: it
/// thinks unless told not to, and wants its reasoning back.
pub(crate) fn is_deepseek_v4(model: &str) -> bool {
    let slug = model_slug(model);
    slug.contains("deepseek-v4") || slug.starts_with("deepseek-flash")
}

/// DeepSeek's V4 class is made to think at a temperature of 1.0: its own API
/// does not look at the field while the model thinks, a relay may.
pub fn thinks_at_one(model: &str, effort: Option<&str>) -> bool {
    is_deepseek_v4(model) && !effort.is_some_and(|e| e.eq_ignore_ascii_case("none"))
}

fn temperature(rt: &ResolvedModelRuntime) -> f64 {
    if thinks_at_one(&rt.model, rt.reasoning_effort.as_deref()) { 1.0 } else { rt.temperature }
}

/// From V4.1 on `reasoning_effort: "none"` is a level too: vLLM switches
/// thinking off with it and does not know DeepSeek's own switch.
fn takes_effort_none(model: &str) -> bool {
    let slug = model_slug(model).replace('.', "-");
    is_deepseek_v4(model) && (slug.contains("deepseek-v4-1") || slug.starts_with("deepseek-flash"))
}

/// Whether requests of this runtime carry `reasoning_effort: "none"`.
pub(crate) fn sends_effort_none(rt: &ResolvedModelRuntime) -> bool {
    rt.reasoning_effort.as_deref().is_some_and(|e| e.eq_ignore_ascii_case("none")) && takes_effort_none(&rt.model) && !crate::model_limits::refused(rt).contains(NO_EFFORT_NONE)
}

/// The thinking level as the servers of the model name it: DeepSeek's V4 class
/// has no "minimal" and "medium", and some servers refuse the words. Where a
/// server refused the word that is sent for one, it gets the level itself.
pub(crate) fn wire_effort(rt: &ResolvedModelRuntime) -> Option<String> {
    let effort = rt.reasoning_effort.as_ref()?;
    let word = match effort.to_lowercase().as_str() {
        "minimal" | "minimum" if is_deepseek_v4(&rt.model) => "low",
        "medium" if is_deepseek_v4(&rt.model) => "high",
        _ => return Some(effort.clone()),
    };
    let refused = crate::model_limits::refused(rt).contains(&format!("effort:{word}"));
    Some(if refused { effort.clone() } else { word.to_string() })
}

/// What is remembered (`model_limits::learn_refused`) of a server that refuses
/// a request without the reasoning of earlier replies.
pub(crate) const WANTS_REASONING: &str = "wants_reasoning_content";
/// Of one that wants a text there, also for replies that had no reasoning.
pub(crate) const NO_EMPTY_REASONING: &str = "reasoning_content.empty";
/// And of one that has a thinking level, but not "none".
pub(crate) const NO_EFFORT_NONE: &str = "reasoning_effort.none";

/// Whether the API wants the `reasoning_content` of all earlier replies back
/// when tools are declared, also of those in earlier turns: DeepSeek's V4 class
/// while it thinks, on any provider, and models whose server asked for it.
/// Without it a strict server answers 400, and the model does not know why it
/// did what it did.
pub fn takes_reasoning_back(rt: &ResolvedModelRuntime) -> bool {
    let spec = find_provider_spec(&rt.provider_name);
    let carries = match rt.api.as_str() {
        "chat_completions" => !spec.is_some_and(|s| s.strip_history_reasoning),
        "responses" => spec.and_then(|s| s.responses).is_some_and(|c| c.reasoning_replay == "plaintext"),
        _ => false,
    };
    if !carries || rt.reasoning_effort.as_deref().is_some_and(|e| e.eq_ignore_ascii_case("none")) {
        return false;
    }
    let refused = crate::model_limits::refused(rt);
    let own = rt.provider_name == "deepseek" && model_slug(&rt.model).contains("deepseek-reasoner");
    !refused.contains("reasoning_content") && (own || is_deepseek_v4(&rt.model) || refused.contains(WANTS_REASONING))
}

/// Whether thinking can be turned off on the wire for this model: an explicit
/// switch (`thinking`, `enable_thinking`), DeepSeek on any endpoint, Anthropic.
/// Elsewhere an effort of "none" is simply left out, and the model thinks at
/// its default, more than at "low".
pub fn thinking_switch(rt: &crate::config::ResolvedModelRuntime) -> bool {
    let slug = model_slug(&rt.model);
    !rt.thinking_style.is_empty() || !model_thinking_style(&slug).is_empty() || slug.starts_with("deepseek") || is_deepseek_v4(&rt.model) || rt.api == "anthropic_messages" || rt.backend == "anthropic"
}

/// The thinking levels a chat can choose for this model, in the order of
/// [`crate::effort::LEVELS`]; empty when the model takes none (the app then
/// shows no choice, and the chat's choice waits for a model that does). Kept
/// to what is known to work: a level a model refuses anyway gives way to the
/// nearest one it takes and is left out for an hour (`effort:<level>` in
/// [`crate::model_limits::refused`]). "adaptive" is never one of them.
pub fn effort_levels(rt: &ResolvedModelRuntime) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = model_effort_levels(rt).to_vec();
    if out.is_empty() {
        return out;
    }
    // The preset's own level works for this user; "none" only where thinking can be switched off.
    if let Some(own) = rt.preset_effort.as_deref().and_then(|e| crate::effort::normalize(e).ok().flatten()) {
        if !out.contains(&own) && (own != "none" || out.contains(&"none")) {
            out.push(own);
        }
    }
    let refused = crate::model_limits::refused(rt);
    out.retain(|l| !refused.contains(&format!("effort:{l}")));
    out.sort_by_key(|l| crate::effort::LEVELS.iter().position(|x| x == l));
    out
}

/// `(major, minor)` of an OpenAI GPT name: "gpt-5.2-mini" is (5, 2), "gpt-5" (5, 0).
fn gpt_version(slug: &str) -> Option<(u32, u32)> {
    let v = slug.strip_prefix("gpt-")?.split('-').next()?;
    let (major, minor) = v.split_once('.').unwrap_or((v, "0"));
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn model_effort_levels(rt: &ResolvedModelRuntime) -> &'static [&'static str] {
    const ALWAYS_ON: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
    let slug = model_slug(&rt.model);
    let name = crate::bedrock::known_as(rt);
    let lc = name.to_lowercase();
    let spec = find_provider_spec(&rt.provider_name);
    let is_custom = spec.is_none() || spec.is_some_and(|s| s.name == "custom");
    if rt.backend == "gemini_web" || rt.api == "gemini_web" {
        return crate::effort::LEVELS;
    }
    let bedrock = rt.backend == "bedrock" || rt.api == "bedrock_converse";
    let gateway = spec.is_some_and(|s| s.is_gateway);
    if lc.contains("claude") && (rt.api == "anthropic_messages" || bedrock || gateway) {
        return if claude_rule(&name, ALWAYS_THINKS) {
            ALWAYS_ON
        } else if claude_rule(&name, ADAPTIVE_ONLY) || claude_rule(&name, ADAPTIVE) || claude_budget(&name) {
            crate::effort::LEVELS
        } else {
            &[]
        };
    }
    if bedrock {
        // The Converse API sends thinking settings only to Claude.
        return &[];
    }
    // Custom and unknown relay providers always expose all 7 levels so models
    // like deepseek-v4-1-flash-1017 or qwen4-uncensored can be tuned freely.
    if is_custom {
        return crate::effort::LEVELS;
    }
    let openai_reasoner = ["gpt-5", "gpt-6", "gpt-oss", "o1", "o3", "o4"].iter().any(|p| slug.starts_with(p)) && !slug.contains("chat");
    if openai_reasoner {
        if gpt_version(&slug).is_some() && slug.contains("-pro") {
            return &[];
        }
        return crate::effort::LEVELS;
    }
    if KIMI_K3.contains(&slug.as_str()) {
        return crate::effort::LEVELS;
    }
    if KIMI_ALWAYS_THINKING.contains(&slug.as_str()) {
        return &[];
    }
    // Providers that turn levels into their own (Mistral, MiniMax).
    if let Some(sp) = spec.filter(|s| !s.effort_remap.is_empty() && rt.api == "chat_completions") {
        if sp.implicit_reasoning_models.iter().any(|p| lc.contains(p)) {
            return &[];
        }
        return crate::effort::LEVELS;
    }
    // DeepSeek thinks unless told `thinking: disabled`, on any endpoint.
    if slug.starts_with("deepseek") {
        return crate::effort::LEVELS;
    }
    let glm_switch = rt.provider_name == "zhipu" && (slug.starts_with("glm-4.6") || slug.starts_with("glm-4.7") || slug.starts_with("glm-5"));
    if KIMI_THINKING.contains(&slug.as_str()) || !model_thinking_style(&slug).is_empty() || !rt.thinking_style.is_empty() || glm_switch || rt.provider_name == "dashscope" || slug.starts_with("qwen") {
        return crate::effort::LEVELS;
    }
    if let Some(g) = slug.strip_prefix("gemini-") {
        return if g.starts_with("2.5-") || g.starts_with('3') {
            crate::effort::LEVELS
        } else {
            &[]
        };
    }
    if slug.starts_with("grok-3-mini") {
        return crate::effort::LEVELS;
    }
    if rt.preset_effort.as_deref().is_some_and(|e| crate::effort::normalize(e).ok().flatten().is_some()) {
        return crate::effort::LEVELS;
    }
    &[]
}

/// Claude models with a thinking budget (3.7 Sonnet, the 4 generation before adaptive thinking).
fn claude_budget(model: &str) -> bool {
    let lc = model.to_lowercase();
    lc.contains("claude-3-7") || lc.contains("claude-3.7") || claude_version(model).is_some_and(|(family, major, _)| ["haiku", "sonnet", "opus"].contains(&family.as_str()) && major >= 4)
}

fn thinking_extra(style: &str, on: bool) -> Option<Value> {
    match style {
        "thinking_type" => Some(json!({ "thinking": { "type": if on { "enabled" } else { "disabled" } } })),
        "enable_thinking" => Some(json!({ "enable_thinking": on })),
        "reasoning_split" => Some(json!({ "reasoning_split": on })),
        _ => None,
    }
}

/// Models that take a fixed temperature (reasoning models).
fn supports_temperature(model: &str, effort: Option<&str>) -> bool {
    if KIMI_K3.contains(&model_slug(model).as_str()) {
        return false;
    }
    let name = model.to_lowercase();
    if name.contains("gpt-6") {
        return effort.is_some_and(|e| e.eq_ignore_ascii_case("none"));
    }
    !["gpt-5", "o1", "o3", "o4"].iter().any(|t| name.contains(t))
}

fn requires_max_completion_tokens(model: &str) -> bool {
    let slug = model_slug(model);
    KIMI_K3.contains(&slug.as_str())
        || slug.contains("gpt-5")
        || ["o1", "o3", "o4"].iter().any(|p| slug == *p || slug.starts_with(&format!("{p}-")) || slug.starts_with(&format!("{p}.")))
}

/// Adds reasoning settings to a Chat Completions body (`_build_kwargs` upstream).
/// Returns whether the provider thinks (assistant history then needs `reasoning_content`).
fn apply_chat_reasoning(body: &mut Value, runtime: &ResolvedModelRuntime, spec: Option<&ProviderSpec>) -> bool {
    let model = runtime.model.as_str();
    let slug = model_slug(model);
    let name = spec.map(|s| s.name).unwrap_or("");
    let effort = wire_effort(runtime);
    let effort = effort.as_deref();
    let mut semantic = effort.map(|e| {
        let e = e.to_lowercase();
        if e == "minimum" { "minimal".to_string() } else { e }
    });
    let mut wire: Option<String> = effort.map(ToString::to_string);
    if KIMI_K3.contains(&slug.as_str()) {
        if let Some(s) = &semantic {
            if s == "none" || s == "minimal" {
                wire = None;
            } else {
                let v = if ["low", "high", "max"].contains(&s.as_str()) { s.clone() } else { "max".into() };
                semantic = Some(v.clone());
                wire = Some(v);
            }
        }
    }
    if name == "dashscope" && semantic.as_deref() == Some("minimal") {
        wire = Some("minimum".into());
    } else if name == "deepseek" && semantic.as_deref() == Some("minimal") {
        // The older models; the V4 class was seen to above.
        semantic = Some("low".into());
        wire = Some("low".into());
    }
    let strip = spec.is_some_and(|s| s.implicit_reasoning_models.iter().any(|p| model.to_lowercase().contains(p)));
    if !strip {
        if let (Some(sp), Some(s)) = (spec, semantic.clone()) {
            if let Some((_, mapped)) = sp.effort_remap.iter().find(|(k, _)| *k == s) {
                wire = (!mapped.is_empty()).then(|| mapped.to_string());
                semantic = Some(if mapped.is_empty() { "none".into() } else { mapped.to_string() });
            }
        }
    }
    let sem = semantic.as_deref().unwrap_or("");
    if !strip {
        if let Some(w) = wire.as_ref().filter(|_| sem != "none") {
            body["reasoning_effort"] = json!(w);
        } else if sends_effort_none(runtime) {
            body["reasoning_effort"] = json!("none");
        }
    }
    if effort.is_some() {
        let on = !matches!(sem, "none" | "minimal");
        let mut styles: Vec<&str> = Vec::new();
        if !runtime.thinking_style.is_empty() {
            styles.push(runtime.thinking_style.as_str());
        } else if name == "zhipu" && ["glm-4.6", "glm-4.7", "glm-5", "glm-5.1", "glm-5.2"].contains(&slug.as_str()) {
            styles.push("thinking_type");
        }
        let ms = model_thinking_style(&slug);
        if !ms.is_empty() && !styles.contains(&ms) {
            styles.push(ms);
        }
        // DeepSeek thinks unless told `thinking: disabled`, whatever the effort
        // says; behind a relay too. Only the switch off is sent: on is its default.
        if sem == "none" && styles.is_empty() && (slug.starts_with("deepseek") || is_deepseek_v4(model)) {
            styles.push("thinking_type");
        }
        for st in styles {
            if !on && KIMI_ALWAYS_THINKING.contains(&slug.as_str()) {
                continue;
            }
            if let Some(extra) = thinking_extra(st, on) {
                crate::config::deep_merge(body, extra);
            }
        }
        let gw = spec.map(|s| s.gateway_reasoning_style).unwrap_or("");
        if gw == "reasoning_effort" && !ms.is_empty() && (on || !KIMI_ALWAYS_THINKING.contains(&slug.as_str())) && !sem.is_empty() {
            crate::config::deep_merge(body, json!({ "reasoning": { "effort": sem } }));
        }
        if KIMI_THINKING.contains(&slug.as_str()) {
            if let Some(o) = body.as_object_mut() {
                o.remove("reasoning_effort");
            }
        }
    }
    let explicit = effort.is_some()
        && !matches!(sem, "none" | "minimal")
        && (!runtime.thinking_style.is_empty() || !model_thinking_style(&slug).is_empty());
    explicit || takes_reasoning_back(runtime)
}

// ---------------------------------------------------------------------------
// Chat Completions

const CHAT_MSG_KEYS: &[&str] = &["role", "content", "tool_calls", "tool_call_id", "name", "reasoning_content", "reasoning_details"];
const GEMINI_SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

/// Joins all-text block lists into one string (some servers reject arrays).
fn flatten_text_blocks(content: &Value) -> Option<String> {
    let blocks = content.as_array()?;
    if !blocks.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("text")) {
        return None;
    }
    Some(blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"))
}

fn chat_messages(system_prompt: &str, messages: &[Value], spec: Option<&ProviderSpec>, thinking: bool) -> Vec<Value> {
    let gemini = spec.is_some_and(|s| s.name == "gemini");
    let keep_reasoning = !spec.is_some_and(|s| s.strip_history_reasoning);
    let mut out = Vec::with_capacity(messages.len() + 1);
    if !system_prompt.trim().is_empty() {
        out.push(json!({ "role": "system", "content": system_prompt }));
    }
    for m in messages {
        let Some(obj) = m.as_object() else { continue };
        let mut clean: Map<String, Value> =
            obj.iter().filter(|(k, _)| CHAT_MSG_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !keep_reasoning {
            clean.remove("reasoning_content");
        }
        if !spec.is_some_and(|s| s.name == "openrouter") {
            clean.remove("reasoning_details");
        }
        if let Some(c) = clean.get("content") {
            if let Some(s) = flatten_text_blocks(c) {
                clean.insert("content".into(), json!(s));
            }
        }
        if let Some(Value::Array(calls)) = clean.get_mut("tool_calls") {
            for (i, tc) in calls.iter_mut().enumerate() {
                let Some(o) = tc.as_object_mut() else { continue };
                if !gemini {
                    o.remove("extra_content");
                } else if i == 0 && tc.pointer("/extra_content/google/thought_signature").is_none() {
                    // Gemini wants a signature on the first call of each step.
                    crate::config::deep_merge(tc, json!({ "extra_content": { "google": { "thought_signature": GEMINI_SKIP_SIGNATURE } } }));
                }
            }
        }
        let is_assistant = clean.get("role").and_then(Value::as_str) == Some("assistant");
        if is_assistant && thinking && !clean.contains_key("reasoning_content") {
            // DeepSeek-style thinking rejects history without it ("" = no thinking that turn).
            clean.insert("reasoning_content".into(), json!(""));
        }
        out.push(Value::Object(clean));
    }
    if spec.is_some_and(|s| s.name == "mistral") {
        out = mistral_shape(out);
    }
    out
}

/// Mistral takes tool call ids of exactly nine letters and digits only, and
/// no user message right behind a tool result.
fn mistral_shape(messages: Vec<Value>) -> Vec<Value> {
    let short = |id: &str| {
        if id.len() == 9 && id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return id.to_string();
        }
        let mut h = id.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        (0..9)
            .map(|_| {
                let c = b"abcdefghijklmnopqrstuvwxyz0123456789"[(h % 36) as usize] as char;
                h /= 36;
                c
            })
            .collect()
    };
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for mut m in messages {
        if let Some(id) = m.get("tool_call_id").and_then(Value::as_str).map(short) {
            m["tool_call_id"] = json!(id);
        }
        for c in m.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten() {
            let id = short(c.get("id").and_then(Value::as_str).unwrap_or(""));
            c["id"] = json!(id);
        }
        let role = |m: &Value| m.get("role").and_then(Value::as_str).unwrap_or("").to_string();
        if role(&m) == "user" && out.last().is_some_and(|l| role(l) == "tool") {
            out.push(json!({ "role": "assistant", "content": "Understood." }));
        }
        out.push(m);
    }
    out
}

/// Takes request fields out that this model or server refused before.
fn drop_refused(body: &mut Value, refused: &std::collections::BTreeSet<String>) {
    fn everywhere(v: &mut Value, key: &str) {
        match v {
            Value::Object(o) => {
                o.remove(key);
                o.values_mut().for_each(|v| everywhere(v, key));
            }
            Value::Array(a) => a.iter_mut().for_each(|v| everywhere(v, key)),
            _ => {}
        }
    }
    for field in refused {
        match field.as_str() {
            "use_max_completion_tokens" => {
                if let Some(n) = body.as_object_mut().and_then(|o| o.remove("max_tokens")) {
                    body["max_completion_tokens"] = n;
                }
            }
            "cache_control" | "reasoning_content" | "extra_content" | "eager_input_streaming" => everywhere(body, field),
            _ => {
                if let Some(o) = body.as_object_mut() {
                    o.remove(field);
                }
            }
        }
    }
}

/// OpenAI's own services keep requests with the same key near the same cache.
fn takes_cache_key(runtime: &ResolvedModelRuntime) -> bool {
    !runtime.cache_key.is_empty() && (matches!(runtime.backend.as_str(), "azure_openai" | "openai_codex" | "chatgpt") || runtime.api_base.contains("://api.openai.com"))
}

/// Puts a cache marker on a message: the next request reads everything up to
/// it from the cache. Thinking blocks and empty text cannot carry one.
fn mark_cache(msg: &mut Value) -> bool {
    let marker = json!({ "type": "ephemeral" });
    match msg.get_mut("content") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            let text = std::mem::take(s);
            msg["content"] = json!([{ "type": "text", "text": text, "cache_control": marker }]);
            true
        }
        Some(Value::Array(a)) => {
            let Some(last) = a.iter_mut().rev().find(|b| {
                let kind = b.get("type").and_then(Value::as_str).unwrap_or("");
                !matches!(kind, "thinking" | "redacted_thinking") && !(kind == "text" && b.get("text").and_then(Value::as_str).is_some_and(|t| t.trim().is_empty()))
            }) else {
                return false;
            };
            last["cache_control"] = marker;
            true
        }
        _ => false,
    }
}

/// Markers for a growing conversation: the newest message, and the user's
/// message before it, because the cache is looked for only a few blocks back
/// and a round with many tool calls is longer than that.
fn mark_conversation(wire: &mut [Value], first: usize, user: impl Fn(&Value) -> bool) {
    let mut left = 2;
    for i in (first..wire.len()).rev() {
        if (left == 2 || user(&wire[i])) && mark_cache(&mut wire[i]) {
            left -= 1;
            if left == 0 {
                return;
            }
        }
    }
}

pub(crate) fn build_chat_body(runtime: &ResolvedModelRuntime, spec: Option<&ProviderSpec>, system_prompt: &str, messages: &[Value], tools: &[Value]) -> Value {
    let model = runtime.model.as_str();
    let mut body = json!({ "model": model, "stream": true, "stream_options": { "include_usage": true } });
    let thinking = apply_chat_reasoning(&mut body, runtime, spec);
    let mut wire = chat_messages(system_prompt, messages, spec, thinking);
    let refused = crate::model_limits::refused(runtime);
    if thinking && refused.contains(NO_EMPTY_REASONING) {
        for m in &mut wire {
            if m["role"] == "assistant" && m.get("reasoning_content").and_then(Value::as_str).is_none_or(str::is_empty) {
                m["reasoning_content"] = json!(" ");
            }
        }
    }
    let mut tools = tools.to_vec();
    let lc = model.to_lowercase();
    if spec.is_some_and(|s| s.prompt_caching) && (lc.starts_with("anthropic/") || lc.starts_with("claude")) {
        let mut first = 0;
        if wire.first().and_then(|m| m.get("role")).and_then(Value::as_str) == Some("system") {
            mark_cache(&mut wire[0]);
            first = 1;
        }
        // Tool results carry the marker themselves.
        let role = |m: &Value| m.get("role").and_then(Value::as_str).unwrap_or("").to_string();
        let at: Vec<usize> = (first..wire.len()).rev().filter(|i| matches!(role(&wire[*i]).as_str(), "user" | "tool")).collect();
        let newest = at.first().copied();
        let before = at.iter().copied().find(|i| role(&wire[*i]) == "user" && Some(*i) != newest);
        for i in newest.into_iter().chain(before) {
            if role(&wire[i]) == "tool" {
                wire[i]["cache_control"] = json!({ "type": "ephemeral" });
            } else {
                mark_cache(&mut wire[i]);
            }
        }
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({ "type": "ephemeral" });
        }
    }
    body["messages"] = Value::Array(wire);
    let effort = runtime.reasoning_effort.as_deref();
    let server_temp = spec.is_some_and(|s| s.name == "moonshot") && KIMI_SERVER_TEMPERATURE.contains(&model_slug(model).as_str());
    let fixed_temp = spec.is_some_and(|s| s.temperature_overrides.iter().any(|(p, _)| lc.contains(p)));
    if (supports_temperature(model, effort) || fixed_temp) && !server_temp {
        body["temperature"] = json!(temperature(runtime));
    }
    let key = if spec.is_some_and(|s| s.max_completion_tokens) || requires_max_completion_tokens(model) { "max_completion_tokens" } else { "max_tokens" };
    if runtime.max_tokens > 0 {
        body[key] = json!(runtime.max_tokens);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = json!(if runtime.no_tool_calls { "none" } else { "auto" });
    }
    if takes_cache_key(runtime) {
        body["prompt_cache_key"] = json!(runtime.cache_key);
    }
    drop_refused(&mut body, &refused);
    merge_extra_body(&mut body, runtime);
    body
}

fn read_usage(u: &Value, usage: &mut LlmUsage) {
    // A zero says nothing: some relays end with an empty count after the real one.
    let int = |v: Option<&Value>| v.and_then(Value::as_i64).filter(|n| *n > 0);
    if let Some(v) = int(u.get("prompt_tokens")).or_else(|| int(u.get("input_tokens"))) {
        usage.prompt_tokens = v;
    }
    if let Some(v) = int(u.get("completion_tokens")).or_else(|| int(u.get("output_tokens"))) {
        usage.completion_tokens = v;
    }
    if let Some(v) = int(u.pointer("/prompt_tokens_details/cached_tokens"))
        .or_else(|| int(u.pointer("/input_tokens_details/cached_tokens")))
        .or_else(|| int(u.get("prompt_cache_hit_tokens")))
        .or_else(|| int(u.get("cache_read_input_tokens")))
    {
        usage.cache_read_tokens = v;
    }
    if let Some(v) = int(u.pointer("/prompt_tokens_details/cache_write_tokens"))
        .or_else(|| int(u.get("cache_creation_input_tokens")))
    {
        usage.cache_write_tokens = v;
    }
}

/// Providers spell the reason in either case ("MAX_TOKENS", "STOP",
/// "end_turn"); as in Aizen 0.7.14, compare without case.
fn normalize_finish(fr: &str) -> &'static str {
    match fr.to_ascii_lowercase().as_str() {
        "length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded" => "length",
        "tool_calls" | "function_call" | "tool_use" => "tool_calls",
        "refusal" | "content_filter" | "safety" | "prohibited_content" | "recitation" | "blocklist" => "refusal",
        // DeepSeek without room on its servers, vLLM, and gateways that lost the model.
        "insufficient_system_resource" | "aborted" | "abort" | "error" | "network_error" => "broken",
        _ => "stop",
    }
}

/// The reason of a piece, when it gives one: some relays send an empty text
/// with every piece, also after the real reason.
fn finish_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !matches!(*s, "" | "null"))
}

/// A reply the server broke off itself is no finished one. What came is
/// continued or asked for again (`runner`); with nothing to go on it is an
/// error like an overload, so there is a pause before the next try.
fn note_broken(out: &mut LlmResponse) -> Result<(), ProviderError> {
    if out.finish_reason != "broken" {
        return Ok(());
    }
    if out.content.trim().is_empty() && !out.tool_calls.iter().any(|c| is_whole(&c.arguments)) {
        let e = ProviderError::new(ErrorKind::Server, "The model's server broke the reply off before anything came (no resources or an error there).");
        return Err(ProviderError { spent: out.usage.clone(), ..e });
    }
    out.finish_reason.clear();
    (out.cut, out.broken) = (true, true);
    Ok(())
}

/// An error a server puts into a stream that had begun well, or answers with
/// status 200: `{"error": …}`, or the bare error object of vLLM and gateways.
fn error_in_stream(event: &str, data: &str, ev: Option<&Value>) -> Option<ProviderError> {
    let Some(ev) = ev else { return (event == "error" && !data.is_empty()).then(|| ProviderError::in_stream(data)) };
    let named = ev.get("error").is_some_and(|e| !e.is_null() && *e != json!({}) && *e != json!(""));
    let bare = || {
        let is = |k: &str| ev.get(k).and_then(Value::as_str) == Some("error");
        let code = ev.get("code").or_else(|| ev.get("status")).and_then(|c| c.as_i64().or_else(|| c.as_str()?.parse().ok()));
        ev.get("choices").is_none() && (event == "error" || is("object") || is("type") || (ev.get("message").is_some_and(Value::is_string) && code.is_some_and(|c| c >= 400)))
    };
    (named || bare()).then(|| ProviderError::in_stream(data))
}

/// Text of a Mistral-style `thinking` block (string or list of text blocks).
fn block_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(block_text).collect(),
        Value::Object(o) => o.get("text").map(block_text).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Tool calls put together from stream pieces. Servers differ: some leave out
/// the index, some give every parallel call the index 0, some send no id, or
/// the same one for all calls, or a new one with every piece; some repeat the
/// name in every piece.
#[derive(Default)]
struct CallParts {
    calls: Vec<ToolCall>,
    slots: BTreeMap<u64, usize>,
    /// One for the arguments of each call.
    watches: Vec<LoopWatch>,
}

/// The arguments of a call are all there.
fn is_whole(arguments: &str) -> bool {
    matches!(serde_json::from_str::<Value>(arguments), Ok(Value::Object(_)))
}

/// The call a piece belongs to, by its place or else by its id.
fn last_of<'a>(calls: &'a [ToolCall], slot: Option<usize>, id: Option<&str>) -> Option<&'a ToolCall> {
    slot.map(|s| &calls[s]).or_else(|| calls.iter().find(|c| id == Some(c.id.as_str())))
}

impl CallParts {
    fn add(&mut self, piece: &Value) {
        let id = piece.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let name = piece.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
        let args = match piece.pointer("/function/arguments") {
            Some(Value::String(s)) => s.clone(),
            Some(v @ Value::Object(_)) => v.to_string(),
            _ => String::new(),
        };
        let index = piece.get("index").and_then(Value::as_u64);
        let slot = match index {
            Some(i) => self.slots.get(&i).copied(),
            None => match id {
                Some(id) => self.calls.iter().position(|c| c.id == id),
                None if name.is_empty() => self.calls.len().checked_sub(1),
                None => None,
            },
        };
        // The same place with a name of its own is another call when the id is
        // another one too, or when the call that is there has all it needs.
        let slot = slot.filter(|s| {
            let c = &self.calls[*s];
            if name.is_empty() || c.name.is_empty() {
                return true;
            }
            let whole = is_whole(&c.arguments);
            let begun = !c.arguments.trim().is_empty();
            let new_id = id.is_some_and(|id| !c.id.is_empty() && c.id != id);
            // Half a call goes on, whatever id its next piece has.
            let goes_on = c.name == name && begun && !whole;
            let next = whole && (c.name != name || args.trim_start().starts_with('{'));
            !(next || (new_id && !goes_on))
        });
        // The whole call once more at the end of the stream.
        if slot.is_none() && !args.is_empty() && last_of(&self.calls, index.and_then(|i| self.slots.get(&i).copied()), id).is_some_and(|c| c.name == name && c.arguments == args && id.is_none_or(|id| c.id == id)) {
            return;
        }
        let slot = slot.unwrap_or_else(|| {
            self.calls.push(ToolCall { id: String::new(), name: String::new(), arguments: String::new(), extra: None });
            self.watches.push(LoopWatch::for_arguments());
            self.calls.len() - 1
        });
        if let Some(i) = index {
            self.slots.insert(i, slot);
        }
        let c = &mut self.calls[slot];
        if let Some(id) = id {
            c.id = id.to_string();
        }
        if c.name != name {
            c.name.push_str(name);
        }
        c.arguments.push_str(&args);
        self.watches[slot].push(&args);
        if let Some(extra) = piece.get("extra_content").filter(|v| v.is_object()) {
            c.extra = Some(extra.clone());
        }
    }

    /// The call whose arguments go round in a circle and do not get to their
    /// end, or that is followed by blanks for ever. (One that has all it needs
    /// may hold whatever it likes.)
    fn stuck(&self) -> Option<usize> {
        let blanks = |w: &LoopWatch, c: &ToolCall| w.good() >= c.arguments.trim_end().len();
        self.watches.iter().zip(&self.calls).position(|(w, c)| w.is_stuck() && (blanks(w, c) || !is_whole(&c.arguments)))
    }

    /// The same call up to where it began to repeat itself. Whether that is all
    /// it needs: the model may have got stuck behind the last bracket.
    fn leave_loop(&mut self, at: usize) -> bool {
        let args = &mut self.calls[at].arguments;
        let good = self.watches[at].good().min(args.len());
        let good = (0..=good).rev().find(|i| args.is_char_boundary(*i)).unwrap_or(0);
        args.truncate(good);
        is_whole(args)
    }

    fn finish(self) -> Vec<ToolCall> {
        let mut seen = HashSet::new();
        self.calls
            .into_iter()
            .filter(|c| !c.name.trim().is_empty())
            .map(|mut c| {
                // Results find their call by the id.
                if c.id.is_empty() || !seen.insert(c.id.clone()) {
                    // Unique over the whole chat: some providers insist.
                    c.id = format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]);
                }
                c
            })
            .collect()
    }
}

/// Joins OpenRouter's `reasoning_details` pieces: they go back as they came.
fn add_reasoning_details(all: &mut Vec<Value>, pieces: &[Value]) {
    for p in pieces {
        let same = |a: &Value, k: &str| a.get(k) == p.get(k);
        match all.last_mut().filter(|l| p.get("index").is_some() && same(l, "index") && same(l, "type")) {
            Some(last) => {
                for (k, v) in p.as_object().into_iter().flatten() {
                    match (k.as_str(), last.get(k).and_then(Value::as_str), v.as_str()) {
                        ("text" | "summary" | "data", Some(old), Some(new)) => last[k] = json!(format!("{old}{new}")),
                        (_, _, _) if !v.is_null() => last[k] = v.clone(),
                        _ => {}
                    }
                }
            }
            None => all.push(p.clone()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_openai_compat(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    spec: Option<&ProviderSpec>,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    let body = build_chat_body(runtime, spec, system_prompt, messages, tools);
    let url = if runtime.backend == "azure_openai" {
        join_url(&format!("{}/openai/v1", runtime.api_base.trim_end_matches('/')), "/chat/completions")
    } else {
        join_url(&runtime.api_base, "/chat/completions")
    };
    let mut req = http.post(&url).json(&body);
    if !runtime.api_key.is_empty() {
        req = if runtime.backend == "azure_openai" { req.header("api-key", &runtime.api_key) } else { req.bearer_auth(&runtime.api_key) };
    }
    let resp = send(apply_headers(req, runtime), headers_timeout(runtime), &chunk_tx, cancel_rx).await?;

    let mut out = LlmResponse::default();
    let mut calls = CallParts::default();
    let mut details: Vec<Value> = Vec::new();
    // The reply is complete; only the count of tokens may still come.
    let finished = AtomicBool::new(false);
    let mut heard = false;
    // The answer came in one piece: nothing of it can be missing.
    let mut whole = false;
    let ended = read_sse(resp, stream_idle_timeout(runtime), ONLY_COMMENTS, &finished, &chunk_tx, cancel_rx, |event, data| {
        let ev = serde_json::from_str::<Value>(data).ok();
        if let Some(e) = error_in_stream(event, data, ev.as_ref()) {
            return if finished.load(Ordering::Relaxed) { Ok(true) } else { Err(e) };
        }
        let Some(ev) = ev else { return Ok(false) };
        heard = true;
        if let Some(u) = ev.get("usage").filter(|u| u.is_object()) {
            read_usage(u, &mut out.usage);
        }
        let Some(choices) = ev.get("choices").and_then(Value::as_array) else { return Ok(false) };
        for choice in choices {
            if let Some(fr) = finish_of(choice.get("finish_reason")) {
                out.finish_reason = normalize_finish(fr).to_string();
                finished.store(out.finish_reason != "broken", Ordering::Relaxed);
            }
            // `message`: the whole answer of a server that does not stream.
            let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) else { continue };
            whole |= choice.get("delta").is_none();
            if finish_of(choice.get("finish_reason")).is_none() && delta.get("content").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) {
                // A server that gives a reason too early.
                finished.store(false, Ordering::Relaxed);
            }
            if let Some(d) = delta.get("reasoning_details").and_then(Value::as_array) {
                add_reasoning_details(&mut details, d);
            }
            // The first name that has something: gateways fill one, or both with
            // the same words, or leave `null` under the other.
            if let Some(rc) = ["reasoning_content", "reasoning", "reasoning_text"].iter().filter_map(|k| delta.get(*k)?.as_str()).find(|s| !s.is_empty()) {
                out.reasoning.push_str(rc);
                let _ = chunk_tx.send(StreamChunk::ReasoningDelta(rc.to_string()));
            }
            match delta.get("content") {
                Some(Value::String(txt)) if !txt.is_empty() => {
                    out.content.push_str(txt);
                    let _ = chunk_tx.send(StreamChunk::TextDelta(txt.clone()));
                }
                // Mistral Magistral: a list of thinking/text blocks.
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        let (is_thinking, text) = match b.get("type").and_then(Value::as_str) {
                            Some("thinking") => (true, block_text(b.get("thinking").unwrap_or(&Value::Null))),
                            _ => (false, b.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                        };
                        if text.is_empty() {
                            continue;
                        }
                        if is_thinking {
                            out.reasoning.push_str(&text);
                            let _ = chunk_tx.send(StreamChunk::ReasoningDelta(text));
                        } else {
                            out.content.push_str(&text);
                            let _ = chunk_tx.send(StreamChunk::TextDelta(text));
                        }
                    }
                }
                _ => {}
            }
            for tc in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                calls.add(tc);
            }
        }
        // Nobody sees the arguments of a call arrive: a model stuck in them
        // would go on for hours, up to its output limit.
        Ok(out.finish_reason.is_empty() && calls.stuck().is_some())
    })
    .await?;
    if !heard && !ended {
        return Err(ProviderError::new(ErrorKind::Server, "The server closed the connection without an answer."));
    }
    if let Some(at) = calls.stuck().filter(|_| out.finish_reason.is_empty()) {
        if out.usage.is_empty() {
            // Nobody says what a reply cost that was broken off: about this much.
            let texts = [&out.content, &out.reasoning].into_iter().chain(calls.calls.iter().map(|c| &c.arguments));
            out.spent.completion_tokens = texts.map(|t| crate::context::estimate_tokens(t)).sum::<usize>() as i64;
        }
        out.finish_reason = if calls.leave_loop(at) { "tool_calls" } else { "loop" }.into();
    }
    out.cut = !ended && out.finish_reason.is_empty();
    out.no_reason = ended && !whole && out.finish_reason.is_empty();
    out.tool_calls = calls.finish();
    note_broken(&mut out)?;
    if !details.is_empty() && !out.tool_calls.is_empty() {
        out.replay = Some(json!({ "reasoning_details": details }));
    }
    // StepFun puts the answer in `reasoning` when `content` is empty.
    if out.content.trim().is_empty() && out.tool_calls.is_empty() && spec.is_some_and(|s| s.reasoning_as_content) && !out.reasoning.is_empty() {
        out.content = std::mem::take(&mut out.reasoning);
        let _ = chunk_tx.send(StreamChunk::TextDelta(out.content.clone()));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Responses API

fn responses_user(content: &Value) -> Value {
    let blocks: Vec<Value> = match content {
        Value::String(s) => vec![json!({ "type": "input_text", "text": s })],
        Value::Array(a) => a
            .iter()
            .filter_map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => Some(json!({ "type": "input_text", "text": b.get("text").cloned().unwrap_or(json!("")) })),
                Some("image_url") => b
                    .pointer("/image_url/url")
                    .and_then(Value::as_str)
                    .map(|u| json!({ "type": "input_image", "image_url": u, "detail": "auto" })),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let blocks = if blocks.is_empty() { vec![json!({ "type": "input_text", "text": "" })] } else { blocks };
    json!({ "role": "user", "content": blocks })
}

/// `call_id|item_id` ids from earlier Responses calls -> call id.
fn call_id(id: &str) -> &str {
    id.split('|').next().unwrap_or(id)
}

pub(crate) fn responses_input(messages: &[Value], plaintext_reasoning: bool) -> Vec<Value> {
    let mut items = Vec::new();
    for (idx, m) in messages.iter().enumerate() {
        let content = m.get("content").cloned().unwrap_or(Value::Null);
        match m.get("role").and_then(Value::as_str).unwrap_or("user") {
            "system" => {}
            "assistant" => {
                if let Some(Value::Array(r)) = m.get("reasoning_items") {
                    items.extend(r.iter().cloned());
                } else if plaintext_reasoning {
                    if let Some(r) = m.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        items.push(json!({ "type": "reasoning", "content": [{ "type": "reasoning_text", "text": r }] }));
                    }
                }
                let text = match &content {
                    Value::String(s) => s.clone(),
                    v => flatten_text_blocks(v).unwrap_or_default(),
                };
                if !text.is_empty() {
                    items.push(json!({ "type": "message", "role": "assistant", "status": "completed",
                                       "content": [{ "type": "output_text", "text": text }] }));
                }
                for tc in m.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let id = tc.get("id").and_then(Value::as_str).map(call_id).map(ToString::to_string).unwrap_or_else(|| format!("call_{idx}"));
                    items.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": tc.pointer("/function/name").cloned().unwrap_or(json!("")),
                        "arguments": tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}"),
                    }));
                }
            }
            "tool" => {
                let id = m.get("tool_call_id").and_then(Value::as_str).map(call_id).unwrap_or("call_0");
                let output = match &content {
                    Value::String(s) => s.clone(),
                    v => v.to_string(),
                };
                items.push(json!({ "type": "function_call_output", "call_id": id, "output": output }));
            }
            _ => items.push(responses_user(&content)),
        }
    }
    items
}

pub(crate) fn build_responses_body(runtime: &ResolvedModelRuntime, spec: Option<&ProviderSpec>, system_prompt: &str, messages: &[Value], tools: &[Value]) -> Value {
    let caps = spec.and_then(|s| s.responses);
    let replay = if runtime.backend == "azure_openai" { "encrypted" } else { caps.map(|c| c.reasoning_replay).unwrap_or("none") };
    let model = runtime.model.as_str();
    let effort = wire_effort(runtime);
    let effort = effort.as_deref();
    let mut body = json!({
        "model": model,
        "input": responses_input(messages, replay == "plaintext"),
        "store": false,
        "stream": true,
    });
    if runtime.max_tokens > 0 {
        body["max_output_tokens"] = json!(runtime.max_tokens);
    }
    if !system_prompt.trim().is_empty() {
        body["instructions"] = json!(system_prompt);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .filter_map(|t| {
                    let f = t.get("function")?;
                    Some(json!({
                        "type": "function",
                        "name": f.get("name")?,
                        "description": f.get("description").cloned().unwrap_or(json!("")),
                        "parameters": f.get("parameters").cloned().unwrap_or(json!({ "type": "object" })),
                        "strict": false,
                    }))
                })
                .collect(),
        );
        body["tool_choice"] = json!(if runtime.no_tool_calls { "none" } else { "auto" });
    }
    if takes_cache_key(runtime) {
        body["prompt_cache_key"] = json!(runtime.cache_key);
    }
    let temp_ok = supports_temperature(model, effort) && !(runtime.backend == "azure_openai" && effort.is_some_and(|e| e != "none"));
    if temp_ok {
        body["temperature"] = json!(temperature(runtime));
    }
    let enabled = effort.is_some_and(|e| !e.eq_ignore_ascii_case("none"));
    if (!temp_ok || enabled) && replay == "encrypted" {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    let none_ok = spec.is_some_and(|s| matches!(s.name, "deepseek" | "xiaomi_mimo"));
    if let Some(e) = effort.filter(|_| enabled || none_ok) {
        body["reasoning"] = json!({ "effort": e, "summary": "auto" });
        if none_ok {
            body["reasoning"].as_object_mut().map(|o| o.remove("summary"));
        }
    }
    if matches!(runtime.backend.as_str(), "openai_codex" | "chatgpt") {
        // The ChatGPT backend takes no sampling or length limits.
        if let Some(o) = body.as_object_mut() {
            o.remove("max_output_tokens");
            o.remove("temperature");
            o.insert("instructions".into(), json!(system_prompt));
            o.insert("text".into(), json!({ "verbosity": "medium" }));
            o.insert("parallel_tool_calls".into(), json!(true));
            o.insert("include".into(), json!(["reasoning.encrypted_content"]));
            let mut r = json!({ "summary": "auto" });
            if let Some(e) = effort {
                r["effort"] = json!(e);
            }
            o.insert("reasoning".into(), r);
        }
    }
    drop_refused(&mut body, &crate::model_limits::refused(runtime));
    merge_extra_body(&mut body, runtime);
    body
}

#[allow(clippy::too_many_arguments)]
async fn stream_responses(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    spec: Option<&ProviderSpec>,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    let body = build_responses_body(runtime, spec, system_prompt, messages, tools);
    let url = match runtime.backend.as_str() {
        "azure_openai" => format!("{}/openai/v1/responses", runtime.api_base.trim_end_matches('/')),
        "openai_codex" => join_url(&runtime.api_base, "/codex/responses"),
        _ => join_url(&runtime.api_base, "/responses"),
    };
    let mut req = http.post(&url).json(&body);
    if !runtime.api_key.is_empty() {
        req = if runtime.backend == "azure_openai" { req.header("api-key", &runtime.api_key) } else { req.bearer_auth(&runtime.api_key) };
    }
    let resp = send(apply_headers(req, runtime), headers_timeout(runtime), &chunk_tx, cancel_rx).await?;
    let mut out = LlmResponse::default();
    let mut calls: BTreeMap<String, ToolCall> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut reasoning_items: Vec<Value> = Vec::new();
    let mut done = false;
    let finished = AtomicBool::new(false);
    read_sse(resp, stream_idle_timeout(runtime), ONLY_COMMENTS, &finished, &chunk_tx, cancel_rx, |_, data| {
        let Ok(ev) = serde_json::from_str::<Value>(data) else { return Ok(false) };
        let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let item_key = |ev: &Value| {
            ev.get("item_id").and_then(Value::as_str).map(ToString::to_string).or_else(|| ev.get("output_index").map(|v| v.to_string())).unwrap_or_default()
        };
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(t) = ev.get("delta").and_then(Value::as_str) {
                    out.content.push_str(t);
                    let _ = chunk_tx.send(StreamChunk::TextDelta(t.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(t) = ev.get("delta").and_then(Value::as_str) {
                    out.reasoning.push_str(t);
                    let _ = chunk_tx.send(StreamChunk::ReasoningDelta(t.to_string()));
                }
            }
            "response.reasoning_summary_part.done" => {
                if !out.reasoning.is_empty() && !out.reasoning.ends_with("\n\n") {
                    out.reasoning.push_str("\n\n");
                    let _ = chunk_tx.send(StreamChunk::ReasoningDelta("\n\n".into()));
                }
            }
            "response.output_item.added" => {
                let item = ev.get("item").cloned().unwrap_or(Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let key = item.get("id").and_then(Value::as_str).map(ToString::to_string).unwrap_or_else(|| item_key(&ev));
                    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("call_0");
                    order.push(key.clone());
                    calls.insert(key, ToolCall {
                        id: call_id.to_string(),
                        name: item.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                        arguments: String::new(),
                        extra: None,
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(tc), Some(d)) = (calls.get_mut(&item_key(&ev)), ev.get("delta").and_then(Value::as_str)) {
                    tc.arguments.push_str(d);
                }
            }
            "response.output_item.done" => {
                let item = ev.get("item").cloned().unwrap_or(Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let key = item.get("id").and_then(Value::as_str).map(ToString::to_string).unwrap_or_else(|| item_key(&ev));
                        let entry = calls.entry(key.clone()).or_insert_with(|| {
                            order.push(key.clone());
                            ToolCall { id: String::new(), name: String::new(), arguments: String::new(), extra: None }
                        });
                        if let Some(c) = item.get("call_id").and_then(Value::as_str) {
                            entry.id = c.to_string();
                        }
                        if let Some(n) = item.get("name").and_then(Value::as_str) {
                            entry.name = n.to_string();
                        }
                        if let Some(a) = item.get("arguments").and_then(Value::as_str).filter(|a| !a.is_empty()) {
                            entry.arguments = a.to_string();
                        }
                    }
                    Some("reasoning") => {
                        if item.get("encrypted_content").is_some_and(|v| v.is_string()) {
                            let mut keep = item.clone();
                            if let Some(o) = keep.as_object_mut() {
                                o.remove("status");
                            }
                            reasoning_items.push(keep);
                        }
                        if out.reasoning.is_empty() {
                            let text: String = item
                                .get("summary")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                                .chain(item.get("content").and_then(Value::as_array).into_iter().flatten())
                                .filter_map(|b| b.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n\n");
                            if !text.is_empty() {
                                out.reasoning = text.clone();
                                let _ = chunk_tx.send(StreamChunk::ReasoningDelta(text));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let r = ev.get("response").cloned().unwrap_or(Value::Null);
                if let Some(u) = r.get("usage") {
                    read_usage(u, &mut out.usage);
                }
                let reason = r.pointer("/incomplete_details/reason").and_then(Value::as_str).unwrap_or("");
                out.finish_reason = if reason == "content_filter" {
                    "refusal".into()
                } else if kind == "response.incomplete" || reason == "max_output_tokens" {
                    "length".into()
                } else {
                    "stop".into()
                };
                done = true;
                return Ok(true);
            }
            "error" | "response.failed" => {
                let detail = ev.pointer("/response/error").or_else(|| ev.get("error")).filter(|e| !e.is_null()).cloned().unwrap_or(ev.clone());
                return Err(ProviderError::in_stream(&json!({ "error": detail }).to_string()));
            }
            _ => {}
        }
        Ok(false)
    })
    .await?;
    if !done {
        return Err(ProviderError::new(ErrorKind::Network, "Model stream ended before a terminal response event was received"));
    }
    out.tool_calls = order.into_iter().filter_map(|k| calls.remove(&k)).filter(|c| !c.name.is_empty()).collect();
    // "length" stays: the last call may be cut off.
    if !out.tool_calls.is_empty() && out.finish_reason != "length" {
        out.finish_reason = "tool_calls".into();
    }
    if !reasoning_items.is_empty() {
        out.replay = Some(json!({ "reasoning_items": reasoning_items }));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Anthropic Messages

/// `(family, major, minor)` from names like "claude-opus-4-7" or "claude-sonnet-5".
fn claude_version(model: &str) -> Option<(String, u32, u32)> {
    let lc = model.to_lowercase();
    let i = lc.find("claude-")?;
    let mut parts = lc[i + 7..].split('-');
    let family = parts.next()?.to_string();
    if !family.chars().all(|c| c.is_ascii_lowercase()) || family.is_empty() {
        return None;
    }
    let (major, dotted) = match parts.next()?.split_once('.') {
        Some((a, b)) => (a.parse().ok()?, b.parse().ok()),
        None => (0, None),
    };
    let major: u32 = if major > 0 { major } else { lc[i + 7..].split('-').nth(1)?.parse().ok()? };
    let minor = dotted.or_else(|| parts.next().filter(|p| p.len() <= 2).and_then(|p| p.parse().ok())).unwrap_or(0);
    Some((family, major, minor))
}

fn claude_at_least(model: &str, mins: &[(&str, u32, u32)]) -> bool {
    let Some((family, major, minor)) = claude_version(model) else { return false };
    mins.iter().any(|(f, ma, mi)| *f == family && (major, minor) >= (*ma, *mi))
}

/// Models that take no sampling settings and no thinking budget any more.
const ADAPTIVE_ONLY: &[(&str, u32, u32)] = &[("haiku", 5, 0), ("opus", 4, 7), ("sonnet", 5, 0), ("fable", 5, 0), ("mythos", 5, 0)];
/// Models that decide themselves how much to think (`thinking: adaptive`).
const ADAPTIVE: &[(&str, u32, u32)] = &[("haiku", 5, 0), ("opus", 4, 6), ("sonnet", 4, 6), ("fable", 5, 0), ("mythos", 5, 0)];
/// Models whose thinking cannot be switched off, only kept short.
const ALWAYS_THINKS: &[(&str, u32, u32)] = &[("opus", 5, 5), ("fable", 5, 0), ("mythos", 5, 0)];

/// A Claude of a family or generation this table does not name yet: newer
/// models keep the newest rules.
fn claude_rule(model: &str, mins: &[(&str, u32, u32)]) -> bool {
    match claude_version(model) {
        Some((family, major, _)) if !["haiku", "sonnet", "opus", "fable", "mythos"].contains(&family.as_str()) => major >= 5,
        _ => claude_at_least(model, mins),
    }
}

/// The model refuses `temperature` and its relatives.
pub(crate) fn no_sampling(model: &str) -> bool {
    claude_rule(model, ADAPTIVE_ONLY) || model.eq_ignore_ascii_case("claude-mythos-preview")
}

/// `thinking` and `output_config.effort` for a Claude model. `effort` is what
/// the user chose: nothing (the model decides), "none", "adaptive" or a level.
pub(crate) fn claude_thinking(model: &str, effort: Option<&str>, refused: &std::collections::BTreeSet<String>, max_tokens: u32) -> (Option<Value>, Option<String>) {
    let adaptive = (claude_rule(model, ADAPTIVE) && !refused.contains("thinking.adaptive")) || refused.contains("thinking.enabled");
    // PUNI shows the reasoning; newer models leave it out unless asked.
    let think = || json!({ "type": "adaptive", "display": "summarized" });
    match effort.map(str::trim).filter(|e| !e.is_empty()) {
        None => (adaptive.then(think), None),
        Some("none") => {
            if claude_rule(model, ALWAYS_THINKS) || refused.contains("thinking.disabled") {
                (None, Some("low".into()))
            } else if claude_at_least(model, &[("sonnet", 5, 5)]) {
                (Some(json!({ "type": "between_tools" })), None)
            } else if adaptive {
                (Some(json!({ "type": "disabled" })), None)
            } else {
                (None, None)
            }
        }
        Some(level) if adaptive => {
            let level = match level {
                "adaptive" => return (Some(think()), None),
                "minimal" => "low",
                // "xhigh" came with Opus 4.7.
                "xhigh" if !claude_rule(model, ADAPTIVE_ONLY) => "high",
                l => l,
            };
            (Some(think()), Some(level.to_string()))
        }
        Some(level) => {
            let want = match level {
                "low" | "minimal" => 2_048,
                "high" => 24_000,
                "xhigh" | "max" => 32_000,
                _ => 8_192,
            };
            // The budget is a part of the output: leave room for the answer.
            let budget = want.min(max_tokens.saturating_sub(4_096)).max(1_024);
            (Some(json!({ "type": "enabled", "budget_tokens": budget })), None)
        }
    }
}

fn sanitize_tool_id(id: &str) -> String {
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return id.to_string();
    }
    let mut safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(48).collect();
    safe = safe.trim_matches('_').to_string();
    if safe.is_empty() {
        safe = "toolu".into();
    }
    // Short stable suffix so different ids stay different.
    let h = id.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    format!("{safe}_{:08x}", h as u32)
}

pub(crate) fn convert_messages_to_anthropic(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        if role == "system" {
            continue;
        }
        if role == "tool" {
            let id = sanitize_tool_id(m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or(""));
            let content = match m.get("content") {
                Some(Value::String(s)) => json!(s),
                Some(Value::Array(a)) => Value::Array(a.iter().map(anthropic_block).collect()),
                _ => json!(""),
            };
            let block = json!({ "type": "tool_result", "tool_use_id": id, "content": content });
            // All results answering one assistant turn go in a single user message.
            if let Some(prev) = out.last_mut() {
                let only_results = prev.get("role").and_then(|v| v.as_str()) == Some("user")
                    && prev
                        .get("content")
                        .and_then(|c| c.as_array())
                        .is_some_and(|a| a.iter().all(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result")));
                if only_results {
                    if let Some(arr) = prev.get_mut("content").and_then(|c| c.as_array_mut()) {
                        arr.push(block);
                        continue;
                    }
                }
            }
            out.push(json!({ "role": "user", "content": [block] }));
            continue;
        }
        if role == "assistant" {
            let mut blocks = Vec::new();
            for tb in m.get("thinking_blocks").and_then(Value::as_array).into_iter().flatten() {
                blocks.push(tb.clone());
            }
            match m.get("content") {
                Some(Value::String(txt)) if !txt.is_empty() => blocks.push(json!({ "type": "text", "text": txt })),
                Some(Value::Array(a)) => blocks.extend(a.iter().map(anthropic_block)),
                _ => {}
            }
            for tc in m.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                let id = sanitize_tool_id(tc.get("id").and_then(|v| v.as_str()).unwrap_or(""));
                let name = tc.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
                let args_str = tc.pointer("/function/arguments").and_then(|v| v.as_str()).unwrap_or("{}");
                let input: Value = serde_json::from_str(args_str).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
                blocks.push(json!({ "type": "tool_use", "id": id, "name": name, "input": input }));
            }
            if blocks.is_empty() {
                continue;
            }
            // Consecutive assistant messages are merged (Anthropic wants alternation).
            if let Some(prev) = out.last_mut().filter(|p| p.get("role").and_then(Value::as_str) == Some("assistant")) {
                if let Some(arr) = prev.get_mut("content").and_then(Value::as_array_mut) {
                    arr.extend(blocks);
                    continue;
                }
            }
            out.push(json!({ "role": "assistant", "content": blocks }));
            continue;
        }
        let content = match m.get("content") {
            Some(Value::Array(blocks)) => Value::Array(blocks.iter().map(anthropic_block).collect()),
            Some(Value::String(s)) if s.is_empty() => json!("(empty)"),
            Some(c) => c.clone(),
            None => json!("(empty)"),
        };
        // User text after tool results (images, queued messages) joins that message.
        if let Some(prev) = out.last_mut() {
            if prev.get("role").and_then(|v| v.as_str()) == Some("user") {
                let new_blocks = match &content {
                    Value::Array(a) => a.clone(),
                    v => vec![json!({ "type": "text", "text": v.as_str().unwrap_or("") })],
                };
                let prev_content = prev.get("content").cloned().unwrap_or(json!(""));
                let mut merged = match prev_content {
                    Value::Array(a) => a,
                    v => vec![json!({ "type": "text", "text": v.as_str().unwrap_or("") })],
                };
                merged.extend(new_blocks);
                prev["content"] = Value::Array(merged);
                continue;
            }
        }
        out.push(json!({ "role": "user", "content": content }));
    }
    out
}

/// OpenAI content block -> Anthropic content block (images as base64 or URL).
fn anthropic_block(b: &Value) -> Value {
    match b.get("type").and_then(Value::as_str) {
        Some("image_url") => {
            let url = b.pointer("/image_url/url").and_then(Value::as_str).unwrap_or("");
            if let Some(rest) = url.strip_prefix("data:") {
                if let Some((mime, data)) = rest.split_once(";base64,") {
                    return json!({ "type": "image", "source": { "type": "base64", "media_type": mime, "data": data } });
                }
            }
            json!({ "type": "image", "source": { "type": "url", "url": url } })
        }
        Some(_) => b.clone(),
        // A bare object from a tool: send it as text.
        None => json!({ "type": "text", "text": b.to_string() }),
    }
}

pub(crate) fn build_anthropic_body(runtime: &ResolvedModelRuntime, spec: Option<&ProviderSpec>, system_prompt: &str, messages: &[Value], tools: &[Value]) -> Value {
    let model = runtime.model.as_str();
    let effort = runtime.reasoning_effort.as_deref().map(str::to_lowercase);
    let refused = crate::model_limits::refused(runtime);
    let own_api = runtime.api_base.contains("://api.anthropic.com");
    let mut msgs = convert_messages_to_anthropic(messages);
    let mut ant_tools: Vec<Value> = tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            Some(json!({
                "name": f.get("name")?,
                "description": f.get("description").cloned().unwrap_or_else(|| json!("")),
                "input_schema": f.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object"})),
            }))
        })
        .collect();
    let mut system = if system_prompt.trim().is_empty() { Value::Null } else { json!(system_prompt) };
    if own_api {
        // Long arguments (a whole file) arrive while they are written.
        for t in &mut ant_tools {
            t["eager_input_streaming"] = json!(true);
        }
    }
    // Prompt caching, four markers at most: tools, system prompt, the newest
    // message and the user's message before it.
    if spec.is_none_or(|s| s.prompt_caching || s.backend == "anthropic") {
        let marker = json!({ "type": "ephemeral" });
        if let Value::String(s) = &system {
            system = json!([{ "type": "text", "text": s, "cache_control": marker }]);
        }
        mark_conversation(&mut msgs, 0, |m| m.get("role").and_then(Value::as_str) == Some("user"));
        if let Some(last) = ant_tools.last_mut() {
            last["cache_control"] = marker;
        }
    }
    let mut max_tokens = if runtime.max_tokens > 0 { runtime.max_tokens } else { 16_384 };
    let (thinking, level) = claude_thinking(model, effort.as_deref(), &refused, max_tokens);
    let budget = thinking.as_ref().and_then(|t| t.get("budget_tokens")).and_then(Value::as_u64).unwrap_or(0) as u32;
    if budget > 0 {
        max_tokens = max_tokens.max(budget + 4_096);
    }
    let mut body = json!({ "model": model, "max_tokens": max_tokens, "stream": true, "messages": msgs });
    if !system.is_null() {
        body["system"] = system;
    }
    if !no_sampling(model) {
        // Thinking goes with the default temperature only.
        body["temperature"] = json!(if thinking.is_some() { 1.0 } else { runtime.temperature });
    }
    if let Some(t) = thinking {
        body["thinking"] = t;
    }
    if let Some(l) = level {
        body["output_config"] = json!({ "effort": l });
    }
    if !ant_tools.is_empty() {
        body["tools"] = Value::Array(ant_tools);
        if runtime.no_tool_calls {
            body["tool_choice"] = json!({ "type": "none" });
        }
    }
    drop_refused(&mut body, &refused);
    merge_extra_body(&mut body, runtime);
    body
}

async fn stream_anthropic(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    let spec = find_provider_spec(&runtime.provider_name);
    let base = runtime.api_base.trim_end_matches('/');
    let url = if base.ends_with("/v1/messages") || base.ends_with("/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };
    let body = build_anthropic_body(runtime, spec, system_prompt, messages, tools);
    let mut req = http.post(&url).header("anthropic-version", "2023-06-01").json(&body);
    if body.pointer("/thinking/budget_tokens").is_some() && url.contains("://api.anthropic.com") {
        // Claude 4 to 4.5 think between tool calls only when asked to.
        req = req.header("anthropic-beta", "interleaved-thinking-2025-05-14");
    }
    if !runtime.api_key.is_empty() {
        req = req.header("x-api-key", &runtime.api_key);
    }
    let resp = send(apply_headers(req, runtime), headers_timeout(runtime), &chunk_tx, cancel_rx).await?;

    let mut out = LlmResponse::default();
    let mut tc_map: BTreeMap<usize, ToolCall> = BTreeMap::new();
    let mut thinking: BTreeMap<usize, Value> = BTreeMap::new();
    let mut refusal = String::new();
    let finished = AtomicBool::new(false);
    let ended = read_sse(resp, stream_idle_timeout(runtime), ONLY_COMMENTS, &finished, &chunk_tx, cancel_rx, |_, data| {
        let Ok(ev) = serde_json::from_str::<Value>(data) else { return Ok(false) };
        let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(u) = ev.pointer("/message/usage") {
                    let input = u.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let read = u.get("cache_read_input_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let write = u.get("cache_creation_input_tokens").and_then(Value::as_i64).unwrap_or(0);
                    // Anthropic counts cached tokens apart from input_tokens.
                    out.usage.prompt_tokens = input + read + write;
                    out.usage.cache_read_tokens = read;
                    out.usage.cache_write_tokens = write;
                }
            }
            "content_block_start" => {
                let cb = ev.get("content_block").cloned().unwrap_or(Value::Null);
                match cb.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        tc_map.insert(idx, ToolCall {
                            id: cb.get("id").and_then(Value::as_str).unwrap_or("call_0").to_string(),
                            name: cb.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                            // Some compatible servers send the arguments at once.
                            arguments: cb.get("input").filter(|i| i.as_object().is_some_and(|o| !o.is_empty())).map(Value::to_string).unwrap_or_default(),
                            extra: None,
                        });
                    }
                    Some("thinking") => {
                        thinking.insert(idx, json!({ "type": "thinking", "thinking": "", "signature": "" }));
                    }
                    Some("redacted_thinking") => {
                        thinking.insert(idx, cb.clone());
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let delta = ev.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(Value::as_str) {
                            out.content.push_str(t);
                            let _ = chunk_tx.send(StreamChunk::TextDelta(t.to_string()));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                            out.reasoning.push_str(t);
                            let _ = chunk_tx.send(StreamChunk::ReasoningDelta(t.to_string()));
                            if let Some(tb) = thinking.get_mut(&idx) {
                                let cur = tb["thinking"].as_str().unwrap_or("").to_string();
                                tb["thinking"] = json!(cur + t);
                            }
                        }
                    }
                    "signature_delta" => {
                        if let (Some(tb), Some(s)) = (thinking.get_mut(&idx), delta.get("signature").and_then(Value::as_str)) {
                            let cur = tb["signature"].as_str().unwrap_or("").to_string();
                            tb["signature"] = json!(cur + s);
                        }
                    }
                    "input_json_delta" => {
                        if let (Some(tc), Some(pj)) = (tc_map.get_mut(&idx), delta.get("partial_json").and_then(Value::as_str)) {
                            tc.arguments.push_str(pj);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(sr) = finish_of(ev.pointer("/delta/stop_reason")) {
                    out.finish_reason = normalize_finish(sr).to_string();
                }
                if let Some(why) = ev.pointer("/delta/stop_details/category").and_then(Value::as_str) {
                    refusal = why.to_string();
                }
                if let Some(u) = ev.get("usage") {
                    let g = |k: &str| u.get(k).and_then(Value::as_i64);
                    if let Some(v) = g("output_tokens") {
                        out.usage.completion_tokens = v;
                    }
                    // Some gateways only report input use at the end.
                    if let Some(input) = g("input_tokens").filter(|v| *v > 0) {
                        let read = g("cache_read_input_tokens").unwrap_or(out.usage.cache_read_tokens);
                        let write = g("cache_creation_input_tokens").unwrap_or(out.usage.cache_write_tokens);
                        out.usage.prompt_tokens = input + read + write;
                        out.usage.cache_read_tokens = read;
                        out.usage.cache_write_tokens = write;
                    }
                }
            }
            "error" => {
                return Err(ProviderError::in_stream(data));
            }
            "message_stop" => return Ok(true),
            _ => {}
        }
        Ok(false)
    })
    .await?;
    out.cut = !ended && out.finish_reason.is_empty();
    out.no_reason = ended && out.finish_reason.is_empty();
    if out.finish_reason == "refusal" && out.content.trim().is_empty() {
        let why = if refusal.is_empty() { String::new() } else { format!(" ({refusal})") };
        let e = ProviderError::new(ErrorKind::Refused, format!("The model's safety filter declined the request{why}."));
        return Err(ProviderError { spent: out.usage.clone(), ..e });
    }
    out.tool_calls = tc_map.into_values().collect();
    note_broken(&mut out)?;
    // (Where the reply may have broken off behind the name of the tool they stay
    // empty: `runner` asks for the call again.)
    if !(out.cut || out.no_reason) {
        for tc in &mut out.tool_calls {
            if tc.arguments.trim().is_empty() {
                tc.arguments = "{}".into();
            }
        }
    }
    if !thinking.is_empty() {
        out.replay = Some(json!({ "thinking_blocks": thinking.into_values().collect::<Vec<_>>() }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_reasons_compare_without_case() {
        assert_eq!(normalize_finish("MAX_TOKENS"), "length");
        assert_eq!(normalize_finish("Length"), "length");
        assert_eq!(normalize_finish("TOOL_USE"), "tool_calls");
        assert_eq!(normalize_finish("end_turn"), "stop");
        assert_eq!(normalize_finish("STOP"), "stop");
    }
    use crate::config::{resolve_model_runtime, Config, ProviderConfig};

    /// (A key without an address used to go to OpenAI.)
    #[tokio::test]
    async fn nothing_is_sent_to_a_provider_without_an_address() {
        for name in ["azure_openai", "custom", "vllm", "my-gateway"] {
            let (tx, _rx) = mpsc::unbounded_channel();
            let (_keep, cancel) = tokio::sync::watch::channel(false);
            let e = stream_chat(&reqwest::Client::new(), &runtime(name, "gpt-5", None), "", &[], &[], tx, cancel).await.err().expect(name);
            assert!(e.kind == ErrorKind::NoApiKey && e.message.contains("https://api.openai.com/v1"), "{name}: {}", e.message);
        }
        // Nor without a model.
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        let e = stream_chat(&reqwest::Client::new(), &runtime("openai", "", None), "", &[], &[], tx, cancel).await.err().unwrap();
        assert!(e.kind == ErrorKind::NoApiKey && e.message.contains("model"), "{}", e.message);
    }

    fn runtime(provider: &str, model: &str, effort: Option<&str>) -> ResolvedModelRuntime {
        let mut c = Config::default();
        c.agents.defaults.provider = provider.into();
        c.agents.defaults.model = model.into();
        c.agents.defaults.reasoning_effort = effort.map(Into::into);
        c.providers.insert(provider.into(), ProviderConfig { api_key: Some("k".into()), ..Default::default() });
        resolve_model_runtime(&c, None)
    }

    #[test]
    fn anthropic_tool_results_of_one_turn_share_a_user_message() {
        let msgs = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}},
                {"id": "b|x", "type": "function", "function": {"name": "g", "arguments": "{\"x\":1}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "ra"}),
            json!({"role": "tool", "tool_call_id": "b|x", "content": "rb"}),
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}]}),
            json!({"role": "assistant", "content": "ok"}),
            json!({"role": "user", "content": "next"}),
        ];
        let out = convert_messages_to_anthropic(&msgs);
        assert_eq!(out.len(), 5);
        let results = out[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[1]["tool_use_id"], out[1]["content"][1]["id"]);
        assert!(results[1]["tool_use_id"].as_str().unwrap().starts_with("b_x_"));
        assert_eq!(results[2]["type"], "image");
        assert_eq!(out[1]["content"][1]["input"]["x"], 1);
    }

    #[test]
    fn tool_call_pieces_of_different_servers() {
        let join = |pieces: &[Value]| {
            let mut c = CallParts::default();
            pieces.iter().for_each(|p| c.add(p));
            c.finish().into_iter().map(|c| (c.id, c.name, c.arguments)).collect::<Vec<_>>()
        };
        // The usual way.
        let a = join(&[json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": ""}}), json!({"index": 0, "function": {"arguments": "{\"x\""}}), json!({"index": 1, "id": "b", "function": {"name": "list", "arguments": "{}"}}), json!({"index": 0, "function": {"arguments": ":1}"}})]);
        assert_eq!(a, [("a".into(), "read".into(), "{\"x\":1}".into()), ("b".into(), "list".into(), "{}".into())]);
        // Every call says index 0.
        let b = join(&[json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "{}"}}), json!({"index": 0, "id": "b", "function": {"name": "read", "arguments": "{\"y\":2}"}})]);
        assert_eq!(b.len(), 2);
        assert_eq!(b[1].2, "{\"y\":2}");
        // No index, no id, the name repeated.
        let c = join(&[json!({"function": {"name": "read", "arguments": {"p": 1}}}), json!({"function": {"name": "list", "arguments": "{}"}})]);
        assert_eq!((c.len(), c[0].2.as_str()), (2, "{\"p\":1}"));
        assert!(c[0].0.starts_with("call_") && c[0].0 != c[1].0);
        let d = join(&[json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "{"}}), json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "}"}})]);
        assert_eq!(d, [("a".into(), "read".into(), "{}".into())]);
        let shapes = |pieces: &[Value]| join(pieces).into_iter().map(|(_, n, a)| (n, a)).collect::<Vec<_>>();
        let two = [("read".to_string(), "{\"p\":1}".to_string()), ("list".to_string(), "{}".to_string())];
        // Every call says index 0 and has no id.
        assert_eq!(shapes(&[json!({"index": 0, "function": {"name": "read", "arguments": "{\"p\":"}}), json!({"index": 0, "function": {"arguments": "1}"}}), json!({"index": 0, "function": {"name": "list", "arguments": "{}"}})]), two);
        let same = shapes(&[json!({"index": 0, "function": {"name": "read", "arguments": "{\"p\":1}"}}), json!({"index": 0, "function": {"name": "read", "arguments": "{\"p\":2}"}})]);
        assert_eq!(same.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["{\"p\":1}", "{\"p\":2}"]);
        // Counted from 1 with holes, the pieces mixed.
        assert_eq!(shapes(&[json!({"index": 1, "id": "a", "function": {"name": "read", "arguments": "{\"p\""}}), json!({"index": 4, "id": "b", "function": {"name": "list", "arguments": "{"}}), json!({"index": 1, "function": {"arguments": ":1}"}}), json!({"index": 4, "function": {"arguments": "}"}})]), two);
        // A new id and the name with every piece.
        assert_eq!(shapes(&[json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "{\"p\""}}), json!({"index": 0, "id": "b", "function": {"name": "read", "arguments": ":1}"}})]), two[..1]);
        // The whole call once more at the end.
        assert_eq!(shapes(&[json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "{\"p\":1}"}}), json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "{\"p\":1}"}})]), two[..1]);
        // One id for all calls: a result has to find its own.
        let ids = join(&[json!({"index": 0, "id": "call_0", "function": {"name": "read", "arguments": "{\"p\":1}"}}), json!({"index": 1, "id": "call_0", "function": {"name": "list", "arguments": "{}"}})]);
        assert!(ids.len() == 2 && ids[0].0 == "call_0" && ids[1].0 != "call_0");
    }

    /// A server that sends `pieces` one after the other, then closes.
    async fn pieces_server(kind: &'static str, pieces: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut b = vec![0u8; 65_536];
                let _ = s.read(&mut b).await;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n").as_bytes()).await;
                for p in &pieces {
                    let _ = s.write_all(p).await;
                    let _ = s.flush().await;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                let _ = s.shutdown().await;
            }
        });
        format!("http://{addr}/v1")
    }

    async fn ask(base: String) -> Result<LlmResponse, ProviderError> {
        let mut rt = runtime("custom", "m", None);
        rt.api_base = base;
        let (tx, _rx) = mpsc::unbounded_channel();
        // Nobody holds the sender: such a call must run to its end.
        let (_, cancel) = tokio::sync::watch::channel(false);
        stream_chat(&reqwest::Client::new(), &rt, "s", &[json!({"role": "user", "content": "hi"})], &[], tx, cancel).await
    }

    /// A server that reads each request, writes `begin` and then nothing more.
    async fn stalled(begin: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut b = vec![0u8; 65_536];
                let _ = s.read(&mut b).await;
                let _ = s.write_all(begin.as_bytes()).await;
                // Until the other side has had enough.
                while s.read(&mut b).await.is_ok_and(|n| n > 0) {}
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn a_server_that_falls_silent_before_its_reply_is_given_up() {
        let http = reqwest::Client::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let (stop, cancel) = tokio::sync::watch::channel(false);
        let short = Duration::from_millis(300);
        let base = stalled("").await;
        assert_eq!(send(http.post(&base), short, &tx, &mut cancel.clone()).await.unwrap_err().kind, ErrorKind::Timeout);
        // The text of an error does not come: its status has to do.
        let base = stalled("HTTP/1.1 502 X\r\ncontent-length: 100\r\n\r\n").await;
        let resp = http.post(&base).send().await.unwrap();
        let e = error_answer(resp, short, &mut cancel.clone()).await;
        assert_eq!((e.kind, e.status), (ErrorKind::Server, Some(502)));
        // Stop does not wait for it.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = stop.send(true);
        });
        let t = std::time::Instant::now();
        let e = send(http.post(&base), Duration::from_secs(300), &tx, &mut cancel.clone()).await.unwrap_err();
        assert!(e.kind == ErrorKind::Cancelled && t.elapsed() < ERROR_TEXT, "{e} after {:?}", t.elapsed());
    }

    #[tokio::test]
    async fn comments_alone_do_not_keep_a_request_waiting_for_ever() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_stop, mut cancel) = tokio::sync::watch::channel(false);
        let http = reqwest::Client::new();
        let comments = |n: usize| vec![b": keep-alive\n\n".to_vec(); n];
        let base = pieces_server("text/event-stream", comments(1_000)).await;
        let resp = http.get(&base).send().await.unwrap();
        let r = read_sse(resp, Duration::from_millis(200), Duration::from_millis(600), &AtomicBool::new(false), &tx, &mut cancel, |_, _| Ok(false)).await;
        assert!(r.is_err_and(|e| e.kind == ErrorKind::Timeout));
        // A model that does not show its thoughts has nothing else to send for a
        // long time: many times as long as a stream may be silent.
        let base = pieces_server("text/event-stream", [comments(120), vec![b"data: [DONE]\n\n".to_vec()]].concat()).await;
        let resp = http.get(&base).send().await.unwrap();
        let t = std::time::Instant::now();
        let r = read_sse(resp, Duration::from_millis(400), ONLY_COMMENTS, &AtomicBool::new(false), &tx, &mut cancel, |_, _| Ok(false)).await;
        assert!(r.is_ok_and(|ended| ended) && t.elapsed() > Duration::from_millis(1_200));
    }

    #[tokio::test]
    async fn a_claude_call_cut_off_behind_its_name_stays_empty() {
        const NAME: &str = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"read\",\"input\":{}}}\n\n";
        const END: &str = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";
        const STOP: &str = "data: {\"type\":\"message_stop\"}\n\n";
        for (rest, arguments, open) in [(vec![], "", true), (vec![STOP], "", true), (vec![END, STOP], "{}", false)] {
            let pieces = [NAME].into_iter().chain(rest).map(|p| p.as_bytes().to_vec()).collect();
            let mut rt = runtime("anthropic", "claude-sonnet-4-5", None);
            rt.api_base = pieces_server("text/event-stream", pieces).await;
            let (tx, _rx) = mpsc::unbounded_channel();
            let (_stop, cancel) = tokio::sync::watch::channel(false);
            let r = stream_chat(&reqwest::Client::new(), &rt, "s", &[json!({"role": "user", "content": "hi"})], &[], tx, cancel).await.unwrap();
            assert_eq!((r.tool_calls.len(), r.tool_calls[0].arguments.as_str(), r.cut || r.no_reason), (1, arguments, open));
        }
    }

    #[tokio::test]
    async fn characters_cut_between_network_chunks_stay_whole() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Tiếng Việt đủ dấu\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".as_bytes();
        // Cut inside "ế" and inside "đ".
        let at = [body.windows(3).position(|w| w == "ế".as_bytes()).unwrap() + 1, body.windows(2).position(|w| w == "đ".as_bytes()).unwrap() + 1];
        let r = ask(pieces_server("text/event-stream", vec![body[..at[0]].to_vec(), body[at[0]..at[1]].to_vec(), body[at[1]..].to_vec()]).await).await.unwrap();
        assert_eq!(r.content, "Tiếng Việt đủ dấu");
        assert!(!r.cut);
    }

    #[tokio::test]
    async fn odd_endings() {
        // A plain JSON answer although a stream was asked for.
        let json = "{\n \"choices\": [{\"message\": {\"role\": \"assistant\", \"content\": \"xin chào\"}, \"finish_reason\": \"stop\"}],\n \"usage\": {\"prompt_tokens\": 7, \"completion_tokens\": 2}}";
        let r = ask(pieces_server("application/json", vec![json.as_bytes().to_vec()]).await).await.unwrap();
        assert_eq!((r.content.as_str(), r.usage.prompt_tokens, r.cut), ("xin chào", 7, false));
        // The connection ends in the middle.
        let r = ask(pieces_server("text/event-stream", vec![b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n".to_vec()]).await).await.unwrap();
        assert!(r.cut && r.content == "half");
        // It ends in order, and nobody says why. A whole answer in one piece needs no reason.
        let r = ask(pieces_server("text/event-stream", vec![b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\ndata: [DONE]\n\n".to_vec()]).await).await.unwrap();
        assert_eq!((r.no_reason, r.cut), (true, false));
        let r = ask(pieces_server("application/json", vec![b"{\"choices\": [{\"message\": {\"content\": \"all\"}}]}".to_vec()]).await).await.unwrap();
        assert_eq!((r.content.as_str(), r.no_reason, r.cut), ("all", false, false));
        // The last line has no line end.
        let r = ask(pieces_server("text/event-stream", vec![b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}".to_vec()]).await).await.unwrap();
        assert!(!r.cut && r.content == "ok");
        // An error inside the stream keeps its meaning.
        let e = ask(pieces_server("text/event-stream", vec![b"data: {\"error\":{\"message\":\"Rate limit exceeded, try again in 3s\"}}\n\n".to_vec()]).await).await.unwrap_err();
        assert_eq!((e.kind, e.retry_after), (ErrorKind::RateLimited, Some(Duration::from_secs(3))));
    }

    #[tokio::test]
    async fn odd_streams_of_relays() {
        let piece = |v: Value| format!("data: {v}\n\n").into_bytes();
        let sse = |v: Vec<Value>| pieces_server("text/event-stream", v.into_iter().map(piece).collect());
        // The thinking under one name, both, or beside a `null`.
        let r = ask(sse(vec![json!({"choices": [{"delta": {"reasoning_content": null, "reasoning": "think"}}]}), json!({"choices": [{"delta": {"reasoning_content": "ing", "reasoning": "ing"}}]}), json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]})]).await).await.unwrap();
        assert_eq!((r.reasoning.as_str(), r.content.as_str()), ("thinking", "hi"));
        // An empty reason in every piece says nothing, also not after the real one; nor does a count of zero.
        let r = ask(sse(vec![json!({"choices": [{"delta": {"content": "half"}, "finish_reason": ""}]})]).await).await.unwrap();
        assert!(r.cut && r.finish_reason.is_empty());
        let r = ask(
            sse(vec![
                json!({"choices": [{"delta": {"content": "half"}, "finish_reason": "length"}], "usage": {"prompt_tokens": 90, "completion_tokens": 5, "prompt_cache_hit_tokens": 64}}),
                json!({"choices": [{"delta": {"content": ""}, "finish_reason": ""}], "usage": {"prompt_tokens": 0, "completion_tokens": 0, "prompt_tokens_details": {"cached_tokens": 0}}}),
            ])
            .await,
        )
        .await
        .unwrap();
        assert_eq!((r.finish_reason.as_str(), r.usage.prompt_tokens, r.usage.completion_tokens, r.usage.cache_read_tokens), ("length", 90, 5, 64));
        // Comments keep the connection alive, then the whole answer comes at once.
        let whole = json!({"choices": [{"message": {"content": "xin chào", "tool_calls": [{"id": "a", "function": {"name": "read", "arguments": "{}"}}, {"id": "b", "function": {"name": "list", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]});
        let r = ask(pieces_server("text/event-stream", vec![b": keep-alive\n\n".to_vec(), b": keep-alive\n\n".to_vec(), whole.to_string().into_bytes()]).await).await.unwrap();
        assert_eq!((r.content.as_str(), r.tool_calls.len(), r.cut), ("xin chào", 2, false));
        // Errors with status 200, in other shapes than usual.
        for error in ["data: {\"object\":\"error\",\"message\":\"Rate limit exceeded\",\"code\":429}\n\n", "event: error\ndata: Rate limit exceeded\n\n", "data: {\"code\":\"429\",\"message\":\"Too many requests\",\"data\":null}\n\n"] {
            let e = ask(pieces_server("text/event-stream", vec![error.as_bytes().to_vec()]).await).await.unwrap_err();
            assert_eq!(e.kind, ErrorKind::RateLimited, "{error}: {e}");
        }
        // Nothing at all is no reply.
        let e = ask(pieces_server("text/html", vec![b"<html><title>Busy</title></html>".to_vec()]).await).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Server);
        // What goes wrong after the last word does no harm.
        let r = ask(sse(vec![json!({"choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}]}), json!({"error": {"message": "usage is not available"}})]).await).await.unwrap();
        assert_eq!((r.content.as_str(), r.cut), ("done", false));
    }

    #[tokio::test]
    async fn a_connection_that_breaks_after_the_last_word_is_fine() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move {
            for finish in ["\"stop\"", "null"] {
                let (mut s, _) = l.accept().await.unwrap();
                let _ = s.read(&mut vec![0u8; 65_536]).await;
                let data = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"done\"}},\"finish_reason\":{finish}}}]}}\n\n");
                // A chunk, but never the end of the chunks.
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{data}\r\n", data.len()).as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        let r = ask(base.clone()).await.unwrap();
        assert_eq!((r.content.as_str(), r.cut), ("done", false));
        assert_eq!(ask(base).await.unwrap_err().kind, ErrorKind::Network);
    }

    #[tokio::test]
    async fn a_reply_the_server_broke_off_is_not_finished() {
        let sse = |delta: Value, why: &str| pieces_server("text/event-stream", vec![format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": delta, "finish_reason": why}]})).into_bytes()]);
        let r = ask(sse(json!({"content": "One two"}), "insufficient_system_resource").await).await.unwrap();
        assert!(r.cut && r.broken && r.finish_reason.is_empty());
        for delta in [json!({}), json!({"reasoning_content": "Hm"}), json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{\"p"}}]})] {
            assert_eq!(ask(sse(delta, "aborted").await).await.unwrap_err().kind, ErrorKind::Server);
        }
        let r = ask(sse(json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{}"}}]}), "network_error").await).await.unwrap();
        assert!(r.cut && r.tool_calls.len() == 1);
    }

    #[test]
    fn models_without_some_fields() {
        let mut body = json!({"model": "m", "max_tokens": 5, "temperature": 1, "messages": [{"role": "assistant", "content": [{"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}}], "reasoning_content": "r"}]});
        drop_refused(&mut body, &["use_max_completion_tokens", "temperature", "cache_control", "reasoning_content"].iter().map(|s| s.to_string()).collect());
        assert_eq!(body, json!({"model": "m", "max_completion_tokens": 5, "messages": [{"role": "assistant", "content": [{"type": "text", "text": "x"}]}]}));
        let flat = tools_as_text(&[
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "a", "function": {"name": "read", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "a", "name": "read", "content": "text"}),
        ]);
        assert_eq!(flat[0], json!({"role": "assistant", "content": "[Used read {}]"}));
        assert_eq!(flat[1], json!({"role": "user", "content": "[Result of read]\ntext"}));
        // Tools stay in the request when only calling is forbidden.
        let mut rt = runtime("openai", "gpt-4.1", None);
        (rt.no_tool_calls, rt.cache_key) = (true, "k1".into());
        let tools = vec![json!({"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}})];
        let b = build_chat_body(&rt, find_provider_spec("openai"), "", &[], &tools);
        assert_eq!((b["tool_choice"].as_str(), b["tools"].as_array().map(Vec::len), b["prompt_cache_key"].as_str()), (Some("none"), Some(1), Some("k1")));
        let mut rt = runtime("anthropic", "claude-opus-5-5", None);
        rt.no_tool_calls = true;
        assert_eq!(build_anthropic_body(&rt, find_provider_spec("anthropic"), "", &[], &tools)["tool_choice"]["type"], "none");
    }

    #[test]
    fn mistral_gets_its_shape() {
        let out = mistral_shape(vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "call_abc-123", "function": {"name": "f", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_abc-123", "content": "r"}),
            json!({"role": "user", "content": "b"}),
        ]);
        let id = out[1]["tool_calls"][0]["id"].as_str().unwrap();
        assert!(id.len() == 9 && id.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(out[2]["tool_call_id"], id);
        assert_eq!((out.len(), out[3]["role"].as_str()), (5, Some("assistant")));
    }

    #[test]
    fn openrouter_reasoning_goes_back_whole() {
        let mut all = Vec::new();
        add_reasoning_details(&mut all, &[json!({"type": "reasoning.text", "index": 0, "text": "ab", "signature": null})]);
        add_reasoning_details(&mut all, &[json!({"type": "reasoning.text", "index": 0, "text": "c", "signature": "sig"})]);
        add_reasoning_details(&mut all, &[json!({"type": "reasoning.encrypted", "index": 1, "data": "zz"})]);
        assert_eq!(all, [json!({"type": "reasoning.text", "index": 0, "text": "abc", "signature": "sig"}), json!({"type": "reasoning.encrypted", "index": 1, "data": "zz"})]);
        let m = json!({"role": "assistant", "content": "", "reasoning_details": all});
        assert!(chat_messages("", &[m.clone()], find_provider_spec("openrouter"), false)[0].get("reasoning_details").is_some());
        assert!(chat_messages("", &[m], find_provider_spec("openai"), false)[0].get("reasoning_details").is_none());
    }

    #[test]
    fn chat_body_applies_provider_rules() {
        // DeepSeek thinking: thinking toggle + reasoning_content backfill.
        let rt = runtime("deepseek", "deepseek-v4-flash", Some("high"));
        let msgs = vec![json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "yo"}), json!({"role": "user", "content": "again"})];
        let b = build_chat_body(&rt, find_provider_spec("deepseek"), "sys", &msgs, &[]);
        assert_eq!(b["thinking"]["type"], "enabled");
        assert_eq!(b["reasoning_effort"], "high");
        assert_eq!(b["messages"][2]["reasoning_content"], "");
        // Mistral: remap and strip history reasoning.
        let rt = runtime("mistral", "mistral-large", Some("low"));
        let msgs = vec![json!({"role": "assistant", "content": "x", "reasoning_content": "r"})];
        let b = build_chat_body(&rt, find_provider_spec("mistral"), "", &msgs, &[]);
        assert!(b.get("reasoning_effort").is_none());
        assert!(b["messages"][0].get("reasoning_content").is_none());
        // OpenAI reasoning models: max_completion_tokens, no temperature.
        let rt = runtime("openai", "o4-mini", None);
        let b = build_chat_body(&rt, find_provider_spec("openai"), "", &[], &[]);
        assert!(b.get("max_completion_tokens").is_some() && b.get("temperature").is_none());
        // OpenRouter + Claude: cache markers.
        let rt = runtime("openrouter", "anthropic/claude-sonnet-4", None);
        let msgs = vec![json!({"role": "user", "content": "a"}), json!({"role": "assistant", "content": "b"}), json!({"role": "user", "content": "c"})];
        let tools = vec![json!({"type": "function", "function": {"name": "read_file"}})];
        let b = build_chat_body(&rt, find_provider_spec("openrouter"), "sys", &msgs, &tools);
        assert_eq!(b["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["messages"][3]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["tools"][0]["cache_control"]["type"], "ephemeral");
        // Gemini: thought signature placeholder on unsigned calls.
        let rt = runtime("gemini", "gemini-3-pro", None);
        let msgs = vec![json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c", "type": "function", "function": {"name": "f", "arguments": "{}"}}]})];
        let b = build_chat_body(&rt, find_provider_spec("gemini"), "", &msgs, &[]);
        assert_eq!(b["messages"][0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"], GEMINI_SKIP_SIGNATURE);
    }

    #[test]
    fn deepseek_thinks_at_a_temperature_of_one() {
        let of = |model: &str, effort: Option<&str>| {
            let mut rt = runtime("custom", model, effort);
            rt.temperature = 0.7;
            let spec = find_provider_spec("custom");
            build_chat_body(&rt, spec, "", &[], &[])["temperature"].as_f64()
        };
        assert_eq!((of("deepseek-v4-1-flash-1017", Some("xhigh")), of("deepseek-ai/DeepSeek-V4.1-Flash", None)), (Some(1.0), Some(1.0)));
        // Not while it does not think, and no other model.
        assert_eq!((of("deepseek-v4-1-flash-1017", Some("none")), of("qwen4-uncensored", Some("high"))), (Some(0.7), Some(0.7)));
    }

    #[test]
    fn deepseek_gets_its_reasoning_back_on_any_provider() {
        let on = |provider: &str, model: &str, effort: Option<&str>| takes_reasoning_back(&runtime(provider, model, effort));
        assert!(on("custom", "deepseek-ai/deepseek-v4.1-flash-1017", Some("xhigh")) && on("my-relay", "deepseek-v4-1-flash-1017", None) && on("openrouter", "deepseek/deepseek-v4-pro", Some("minimal")));
        assert!(on("deepseek", "deepseek-v4-flash", Some("high")) && on("deepseek", "deepseek-reasoner", None));
        assert!(!on("custom", "deepseek-v4-1-flash-1017", Some("none")) && !on("custom", "deepseek-r1", None) && !on("custom", "gpt-5.2", Some("high")) && !on("anthropic", "claude-opus-5", None));
        let msgs = [json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "yo"}), json!({"role": "assistant", "content": "", "reasoning_content": "Hm."}), json!({"role": "user", "content": "again"})];
        let mut rt = runtime("custom", "deepseek-ai/deepseek-v4.1-flash-1017", Some("xhigh"));
        rt.api_base = "https://reasoning-back.example/v1".into();
        let b = build_chat_body(&rt, find_provider_spec("custom"), "sys", &msgs, &[]);
        assert_eq!((b["messages"][2]["reasoning_content"].as_str(), b["messages"][3]["reasoning_content"].as_str()), (Some(""), Some("Hm.")));
        assert!(b["messages"][1].get("reasoning_content").is_none());
        // Where an empty one is refused it gets a blank, and only there.
        crate::model_limits::learn_refused(&rt, NO_EMPTY_REASONING);
        let b = build_chat_body(&rt, find_provider_spec("custom"), "sys", &msgs, &[]);
        assert_eq!((b["messages"][2]["reasoning_content"].as_str(), b["messages"][3]["reasoning_content"].as_str()), (Some(" "), Some("Hm.")));
        assert!(b["messages"][1].get("reasoning_content").is_none());
        // A server that does not know the field is not asked again.
        crate::model_limits::learn_refused(&rt, "reasoning_content");
        assert!(!takes_reasoning_back(&rt));
        assert!(!build_chat_body(&rt, find_provider_spec("custom"), "sys", &msgs, &[]).to_string().contains("reasoning_content"));
    }

    #[test]
    fn a_relay_of_deepseek_may_be_silent_for_longer() {
        let of = |model: &str, base: &str| {
            let mut rt = runtime("custom", model, None);
            rt.api_base = base.into();
            (stream_idle_timeout(&rt).as_secs(), headers_timeout(&rt).as_secs())
        };
        assert_eq!(of("deepseek-ai/deepseek-v4.1-flash-1017", "https://relay.example/v1"), (900, 900));
        assert_eq!(of("deepseek-v4-flash", "https://api.deepseek.com"), (300, 900));
        // Nothing at all comes from one that collects the whole answer first.
        assert_eq!(of("gpt-5.2", "https://relay.example/v1"), (300, 900));
        // One on this computer reads the prompt before it says anything.
        assert_eq!(of("qwen3:8b", "http://127.0.0.1:11434/v1"), (900, 3600));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_model_is_mentioned_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut told = false;
        let wait = |s: u64| async move { tokio::time::sleep(Duration::from_secs(s)).await };
        with_word(wait(100), SILENCE, &mut told, &tx).await;
        assert!(rx.try_recv().is_err() && !told);
        with_word(wait(500), SILENCE, &mut told, &tx).await;
        assert!(matches!(rx.try_recv(), Ok(StreamChunk::Notice(t)) if t.contains('2')));
        with_word(wait(500), SILENCE, &mut told, &tx).await;
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn responses_body_and_input() {
        let rt = runtime("openai", "gpt-5.1", Some("high"));
        assert_eq!(rt.api, "responses");
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}]}),
            json!({"role": "assistant", "content": "", "reasoning_items": [{"type": "reasoning", "id": "rs_1", "encrypted_content": "zzz", "summary": []}],
                   "tool_calls": [{"id": "call_1|fc_1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_1|fc_1", "content": "done"}),
        ];
        let tools = vec![json!({"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}})];
        let b = build_responses_body(&rt, find_provider_spec("openai"), "sys", &msgs, &tools);
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(b["input"][1]["type"], "reasoning");
        assert_eq!(b["input"][2]["call_id"], "call_1");
        assert_eq!(b["input"][3]["type"], "function_call_output");
        assert_eq!(b["include"][0], "reasoning.encrypted_content");
        assert_eq!(b["reasoning"]["effort"], "high");
        assert_eq!(b["tools"][0]["name"], "f");
        assert!(b.get("temperature").is_none());
    }

    #[test]
    fn anthropic_body_thinking_and_cache() {
        let rt = runtime("anthropic", "claude-sonnet-4-5", Some("medium"));
        let msgs = vec![json!({"role": "user", "content": "a"}), json!({"role": "assistant", "content": "b"}), json!({"role": "user", "content": "c"})];
        let tools = vec![json!({"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}})];
        let b = build_anthropic_body(&rt, find_provider_spec("anthropic"), "sys", &msgs, &tools);
        assert_eq!(b["thinking"]["budget_tokens"], 8192);
        assert_eq!(b["max_tokens"], 64_000);
        assert_eq!(b["temperature"], 1.0);
        // The newest message, the user's one before it, the system prompt and the tools.
        for p in ["/system/0", "/messages/0/content/0", "/messages/2/content/0", "/tools/0"] {
            assert_eq!(b.pointer(&format!("{p}/cache_control/type")), Some(&json!("ephemeral")), "{p}");
        }
        assert_eq!(b.to_string().matches("cache_control").count(), 4);
        assert_eq!(b["tools"][0]["eager_input_streaming"], true);
        let rt = runtime("anthropic", "claude-opus-5", Some("high"));
        let b = build_anthropic_body(&rt, find_provider_spec("anthropic"), "", &[], &[]);
        assert_eq!(b["thinking"]["type"], "adaptive");
        assert_eq!(b["output_config"]["effort"], "high");
        assert!(b.get("temperature").is_none());
        let of = |model: &str, effort: Option<&str>| build_anthropic_body(&runtime("anthropic", model, effort), find_provider_spec("anthropic"), "", &[], &[]);
        assert_eq!(of("claude-sonnet-5", Some("none"))["thinking"]["type"], "disabled");
        assert_eq!(of("claude-sonnet-5-5", Some("none"))["thinking"], json!({"type": "between_tools"}));
        // Cannot be switched off: as little as possible instead.
        let b = of("claude-opus-5-5", Some("none"));
        assert!(b.get("thinking").is_none() && b["output_config"]["effort"] == "low");
        // Nothing chosen: the model decides, and its reasoning can be read.
        assert_eq!(of("claude-opus-4-8", None)["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert!(of("claude-haiku-4-5", None).get("thinking").is_none());
        assert_eq!(of("claude-opus-4.6", Some("xhigh"))["output_config"]["effort"], "high");
        assert_eq!(of("claude-nova-6", Some("max"))["output_config"]["effort"], "max");
        // Thinking blocks come back before tool use.
        let msgs = vec![json!({"role": "assistant", "content": "", "thinking_blocks": [{"type": "thinking", "thinking": "t", "signature": "s"}],
                               "tool_calls": [{"id": "x", "type": "function", "function": {"name": "f", "arguments": "{}"}}]})];
        let out = convert_messages_to_anthropic(&msgs);
        assert_eq!(out[0]["content"][0]["type"], "thinking");
        assert_eq!(out[0]["content"][1]["type"], "tool_use");
    }

    #[test]
    fn effort_levels_follow_the_model() {
        let levels = |provider: &str, model: &str, effort: Option<&str>| effort_levels(&runtime(provider, model, effort));
        const ALL: &[&str] = crate::effort::LEVELS;
        const ALWAYS_ON: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
        assert_eq!(levels("anthropic", "claude-opus-4.6", None), ALL);
        assert_eq!(levels("anthropic", "claude-opus-4-7", None), ALL);
        assert_eq!(levels("anthropic", "claude-opus-5-5", None), ALWAYS_ON, "thinking cannot be switched off");
        assert_eq!(levels("anthropic", "claude-opus-5-5", Some("none")), ALWAYS_ON, "not even when the preset says so");
        assert_eq!(levels("anthropic", "claude-sonnet-4-5", None), ALL);
        assert_eq!(levels("anthropic", "claude-3-7-sonnet-20250219", None), ALL);
        assert!(levels("anthropic", "claude-3-5-sonnet-20241022", None).is_empty());
        assert_eq!(levels("bedrock", "us.anthropic.claude-opus-4-6-v1:0", None), ALL);
        assert!(levels("bedrock", "amazon.nova-pro-v1:0", Some("high")).is_empty());
        assert_eq!(levels("openrouter", "anthropic/claude-opus-4.6", None), ALL);
        assert!(levels("openai", "gpt-4.1", None).is_empty());
        assert_eq!(levels("openai", "o3", None), ALL);
        assert_eq!(levels("openai", "gpt-5", None), ALL);
        assert_eq!(levels("openai", "gpt-5-codex", None), ALL);
        assert_eq!(levels("openai", "gpt-5.1", None), ALL);
        assert_eq!(levels("openai", "gpt-5.2", None), ALL);
        assert_eq!(levels("openai", "gpt-6", None), ALL);
        assert!(levels("openai", "gpt-5-chat-latest", None).is_empty());
        assert_eq!(levels("moonshot", "kimi-k3", None), ALL);
        assert_eq!(levels("moonshot", "kimi-k2.6", None), ALL);
        assert!(levels("moonshot", "kimi-k2.7-code", None).is_empty());
        assert_eq!(levels("mistral", "mistral-large", None), ALL);
        assert!(levels("mistral", "magistral-medium", Some("high")).is_empty());
        assert_eq!(levels("minimax", "MiniMax-M2", None), ALL);
        assert_eq!(levels("deepseek", "deepseek-v4-flash", None), ALL);
        assert_eq!(levels("deepseek", "deepseek-v4-flash", Some("xhigh")), ALL);
        assert_eq!(levels("dashscope", "qwen3.6-plus", None), ALL);
        assert_eq!(levels("gemini", "gemini-2.5-flash", None), ALL);
        assert_eq!(levels("gemini", "gemini-2.5-flash-lite", None), ALL);
        assert_eq!(levels("gemini", "gemini-2.5-pro", None), ALL);
        assert_eq!(levels("gemini", "gemini-3-pro", None), ALL);
        assert!(levels("gemini", "gemini-2.0-flash", None).is_empty());
        assert_eq!(levels("gemini_web", "gemini-3-pro", None), ALL);
        assert_eq!(levels("xai_grok", "grok-3-mini", None), ALL);
        assert!(levels("xai_grok", "grok-4", None).is_empty());
        // Custom and unknown relay providers always expose all 7 levels.
        assert_eq!(levels("custom", "my-model", None), ALL);
        assert_eq!(levels("custom", "my-model", Some("adaptive")), ALL);
        assert_eq!(levels("custom", "my-model", Some("xhigh")), ALL);
        assert_eq!(levels("custom", "deepseek-v4-1-flash-1017", None), ALL);
        assert_eq!(levels("custom", "qwen4-uncensored", None), ALL);
        assert_eq!(levels("unknown-relay", "qwen4-uncensored", None), ALL);
        // The wire gives an unknown model nothing for "none".
        let b = build_chat_body(&runtime("custom", "my-model", Some("none")), find_provider_spec("custom"), "", &[], &[]);
        assert!(b.get("reasoning_effort").is_none() && b.get("thinking").is_none() && b.get("reasoning").is_none(), "{b}");
        // A level the model refused is not offered again.
        let rt = runtime("custom", &format!("refuses-{}", uuid::Uuid::new_v4().simple()), Some("high"));
        crate::model_limits::learn_refused(&rt, "effort:medium");
        assert_eq!(effort_levels(&rt), ["none", "minimal", "low", "high", "xhigh", "max"]);
    }

    #[test]
    fn a_chat_effort_reaches_every_wire() {
        let chat = |provider: &str, model: &str, preset: Option<&str>, chat: Option<&str>| {
            let mut c = Config::default();
            c.agents.defaults.provider = provider.into();
            c.agents.defaults.model = model.into();
            c.agents.defaults.reasoning_effort = preset.map(Into::into);
            c.providers.insert(provider.into(), ProviderConfig { api_key: Some("k".into()), ..Default::default() });
            crate::config::resolve_for_chat(&c, None, chat)
        };
        // DeepSeek is told to stop thinking.
        let rt = chat("deepseek", "deepseek-v4-flash", Some("xhigh"), Some("none"));
        let b = build_chat_body(&rt, find_provider_spec("deepseek"), "", &[], &[]);
        assert_eq!(b["thinking"]["type"], "disabled");
        assert!(b.get("reasoning_effort").is_none(), "{b}");
        let b = build_chat_body(&chat("deepseek", "deepseek-v4-flash", Some("xhigh"), None), find_provider_spec("deepseek"), "", &[], &[]);
        assert_eq!((b["reasoning_effort"].as_str(), b["thinking"]["type"].as_str()), (Some("xhigh"), Some("enabled")), "Auto: the preset's own");
        // A DeepSeek relay gets the levels its model knows, and thinks at all of them but "none".
        for (level, wire) in [("minimal", "low"), ("low", "low"), ("medium", "high"), ("high", "high"), ("xhigh", "xhigh"), ("max", "max")] {
            let b = build_chat_body(&chat("custom", "deepseek-v4-1-flash-1017", None, Some(level)), find_provider_spec("custom"), "", &[], &[]);
            assert_eq!(b["reasoning_effort"], wire, "{level}: {b}");
            assert!(b.get("thinking").is_none(), "{b}");
        }
        let b = build_chat_body(&chat("custom", "my-model", None, Some("medium")), find_provider_spec("custom"), "", &[], &[]);
        assert_eq!(b["reasoning_effort"], "medium", "other models get the word as it is");
        // Off, for DeepSeek's own servers and for vLLM.
        let bg = crate::config::background_runtime(&chat("custom", "deepseek-ai/deepseek-v4.1-flash-1017", None, Some("xhigh")), 1_000);
        let b = build_chat_body(&bg, find_provider_spec("custom"), "", &[], &[]);
        assert_eq!((b["reasoning_effort"].as_str(), b["thinking"]["type"].as_str()), (Some("none"), Some("disabled")), "{b}");
        // Responses.
        let rt = chat("openai", "gpt-5.2", None, Some("xhigh"));
        assert_eq!(rt.api, "responses");
        assert_eq!(build_responses_body(&rt, find_provider_spec("openai"), "", &[], &[])["reasoning"]["effort"], "xhigh");
        // Anthropic: adaptive thinking at that effort.
        let b = build_anthropic_body(&chat("anthropic", "claude-opus-4.6", None, Some("max")), find_provider_spec("anthropic"), "", &[], &[]);
        assert_eq!((b["thinking"]["type"].as_str(), b["output_config"]["effort"].as_str()), (Some("adaptive"), Some("max")));
        let b = build_anthropic_body(&chat("anthropic", "claude-opus-4.6", Some("high"), Some("none")), find_provider_spec("anthropic"), "", &[], &[]);
        assert_eq!(b["thinking"]["type"], "disabled");
        // Bedrock's Claude.
        let b = crate::bedrock::build_body(&chat("bedrock", "us.anthropic.claude-opus-4-6-v1:0", None, Some("low")), "", &[], &[]);
        assert_eq!(b["additionalModelRequestFields"]["output_config"]["effort"], "low");
    }

    #[test]
    fn assistant_message_carries_replay_state() {
        let r = LlmResponse {
            content: "c".into(),
            reasoning: "r".into(),
            tool_calls: vec![ToolCall { id: "1".into(), name: "f".into(), arguments: "{}".into(), extra: Some(json!({"google": {"thought_signature": "s"}})) }],
            replay: Some(json!({"thinking_blocks": [1]})),
            ..Default::default()
        };
        let m = r.assistant_message();
        assert_eq!(m["reasoning_content"], "r");
        assert_eq!(m["thinking_blocks"][0], 1);
        assert_eq!(m["tool_calls"][0]["extra_content"]["google"]["thought_signature"], "s");
    }
}
