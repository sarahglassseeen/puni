//! JSON-RPC client for MCP servers over stdio, Streamable HTTP and the
//! legacy HTTP+SSE transport.
//!
//! Every transport feeds one `Shared` state: requests wait on a oneshot keyed
//! by id; server notifications go out on an mpsc channel; server requests
//! (`ping`, `roots/list`) are answered here.

use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const STDERR_LINES: usize = 40;
/// The client ends every request after some minutes, with all it streams: an
/// event stream has no end, and a call has the time the user gave the tool.
const NO_END: Duration = Duration::from_secs(365 * 24 * 3600);
/// An event stream that has been silent for so long is asked for a sign of life,
/// and given up when none comes: a dead connection says nothing by itself. Not
/// while an answer is awaited: a server that does one thing at a time says
/// nothing until it is done, and each request ends by its own time.
const SSE_SILENCE: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, PartialEq)]
pub enum ErrKind {
    /// The server answered with a JSON-RPC error.
    Rpc(i64),
    /// No answer in time.
    Timeout,
    /// The connection failed. `sent` says whether the request may have
    /// reached the server.
    Transport { sent: bool },
    /// Streamable HTTP answered 404 for our session: the request was not
    /// processed; reconnect and retry.
    SessionExpired,
    /// The server wants (new) OAuth authorization.
    AuthRequired,
    /// Any other HTTP status.
    Http(u16),
}

#[derive(Debug, Clone)]
pub struct RpcError {
    pub kind: ErrKind,
    pub message: String,
}

impl RpcError {
    pub fn new(kind: ErrKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
    fn closed(sent: bool, message: impl Into<String>) -> Self {
        Self::new(ErrKind::Transport { sent }, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A notification from the server: (method, params).
pub type Notification = (String, Value);

type Pending = Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>;

struct Shared {
    next_id: AtomicU64,
    pending: Pending,
    events: mpsc::UnboundedSender<Notification>,
    closed: AtomicBool,
    close_reason: Mutex<Option<String>>,
}

impl Shared {
    fn new(events: mpsc::UnboundedSender<Notification>) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            events,
            closed: AtomicBool::new(false),
            close_reason: Mutex::new(None),
        })
    }

    /// Route one incoming message. Returns the reply to send for a server
    /// request.
    fn dispatch(&self, msg: Value) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        match (method, id) {
            (Some(method), Some(id)) => Some(answer_server_request(&method, id)),
            (Some(method), None) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let _ = self.events.send((method, params));
                None
            }
            (None, Some(id)) => {
                let Some(id) = id.as_u64().or_else(|| id.as_str().and_then(|s| s.parse().ok())) else { return None };
                let tx = self.pending.lock().unwrap().remove(&id);
                if let Some(tx) = tx {
                    let res = match msg.get("error") {
                        Some(e) => {
                            let code = e.get("code").and_then(Value::as_i64).unwrap_or(0);
                            let text = e.get("message").and_then(Value::as_str).unwrap_or("MCP error").to_string();
                            Err(RpcError::new(ErrKind::Rpc(code), text))
                        }
                        None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(res);
                }
                None
            }
            _ => None,
        }
    }

    fn dispatch_any(&self, msg: Value) -> Vec<Value> {
        match msg {
            Value::Array(batch) => batch.into_iter().filter_map(|m| self.dispatch(m)).collect(),
            other => self.dispatch(other).into_iter().collect(),
        }
    }

    fn is_awaited(&self) -> bool {
        !self.pending.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
    }

    fn close(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.close_reason.lock().unwrap() = Some(reason.to_string());
        let waiting: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, tx) in waiting {
            let _ = tx.send(Err(RpcError::closed(true, reason)));
        }
        let _ = self.events.send(("$/closed".into(), json!({ "reason": reason })));
    }
}

fn answer_server_request(method: &str, id: Value) -> Value {
    match method {
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "roots/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "roots": [] } }),
        _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("Method not found: {method}") } }),
    }
}

/// Incremental Server-Sent Events parser (bytes in, `(event, data)` out).
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !self.data.is_empty() {
                    let ev = if self.event.is_empty() { "message".to_string() } else { std::mem::take(&mut self.event) };
                    out.push((ev, self.data.join("\n")));
                }
                self.event.clear();
                self.data.clear();
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line, ""),
            };
            match field {
                "event" => self.event = value.to_string(),
                "data" => self.data.push(value.to_string()),
                _ => {}
            }
        }
        out
    }

    /// Flush an event left without its blank line when the stream ends.
    pub fn finish(&mut self) -> Option<(String, String)> {
        if !self.buf.is_empty() {
            // The last line had no newline: parse it, then flush below.
            if let Some(ev) = self.push(b"\n").pop() {
                return Some(ev);
            }
        }
        if self.data.is_empty() {
            return None;
        }
        let ev = if self.event.is_empty() { "message".to_string() } else { std::mem::take(&mut self.event) };
        let data = self.data.join("\n");
        self.data.clear();
        Some((ev, data))
    }
}

pub struct StdioOptions {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone)]
pub struct HttpOptions {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub client: reqwest::Client,
    /// Config name whose stored OAuth token is sent as the bearer.
    pub oauth: Option<String>,
}

enum Wire {
    Stdio {
        out: mpsc::UnboundedSender<String>,
        child: Mutex<Option<tokio::process::Child>>,
        job: Option<crate::proc::Job>,
        stderr: Arc<Mutex<VecDeque<String>>>,
    },
    Http {
        opts: HttpOptions,
        session: Mutex<Option<String>>,
    },
    Sse {
        opts: HttpOptions,
        post_url: String,
        reader: tokio::task::AbortHandle,
    },
}

pub struct Client {
    shared: Arc<Shared>,
    wire: Wire,
    protocol: Mutex<Option<String>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shared.close("client closed");
        match &self.wire {
            Wire::Stdio { .. } => self.kill(),
            Wire::Sse { reader, .. } => reader.abort(),
            Wire::Http { opts, session } => {
                // Tell the server the session is over (best effort).
                if let Some(sid) = session.lock().unwrap().take() {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let req = opts.client.delete(&opts.url).header("Mcp-Session-Id", sid);
                        handle.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(5), req.send()).await;
                        });
                    }
                }
            }
        }
    }
}

impl Client {
    pub fn spawn_stdio(opts: StdioOptions, events: mpsc::UnboundedSender<Notification>) -> Result<Client, String> {
        let mut cmd = tokio::process::Command::new(&opts.program);
        cmd.args(&opts.args)
            .env_clear()
            .envs(opts.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &opts.cwd {
            cmd.current_dir(cwd);
        }
        crate::proc::hide(&mut cmd);
        let mut child = crate::proc::spawn(&mut cmd).map_err(|e| format!("cannot start '{}': {e}", opts.program))?;
        let job = crate::proc::Job::assign(&child);
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr_pipe = child.stderr.take();
        let shared = Shared::new(events);
        let stderr = Arc::new(Mutex::new(VecDeque::new()));

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = out_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        let reader_shared = shared.clone();
        let reply_tx = out_tx.clone();
        let reader_stderr = stderr.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match lines.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&buf);
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(text) else { continue };
                for reply in reader_shared.dispatch_any(msg) {
                    let _ = reply_tx.send(reply.to_string());
                }
            }
            // Give stderr a moment to drain so the reason is complete.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let tail = reader_stderr.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n");
            let reason = if tail.trim().is_empty() {
                "MCP server process exited".to_string()
            } else {
                format!("MCP server process exited: {}", last_chars(&tail, 600))
            };
            reader_shared.close(&reason);
        });

        if let Some(mut err) = stderr_pipe {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut acc = String::new();
                loop {
                    let n = match err.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                    while let Some(pos) = acc.find('\n') {
                        let line = acc[..pos].trim_end().to_string();
                        acc.drain(..=pos);
                        let mut t = tail.lock().unwrap();
                        t.push_back(line);
                        while t.len() > STDERR_LINES {
                            t.pop_front();
                        }
                    }
                }
                if !acc.trim().is_empty() {
                    tail.lock().unwrap().push_back(acc);
                }
            });
        }

        Ok(Client {
            shared,
            wire: Wire::Stdio { out: out_tx, child: Mutex::new(Some(child)), job, stderr },
            protocol: Mutex::new(None),
        })
    }

    /// Whether the process of a stdio server still runs.
    pub fn runs(&self) -> bool {
        let Wire::Stdio { child, .. } = &self.wire else { return false };
        child.lock().unwrap_or_else(|p| p.into_inner()).as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Ends the process of a stdio server, and all it has started.
    pub fn kill(&self) {
        let Wire::Stdio { child, job, .. } = &self.wire else { return };
        if let Some(job) = job {
            job.terminate();
        }
        if let Some(mut c) = child.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = c.start_kill();
        }
    }

    pub fn http(opts: HttpOptions, events: mpsc::UnboundedSender<Notification>) -> Client {
        Client { shared: Shared::new(events), wire: Wire::Http { opts, session: Mutex::new(None) }, protocol: Mutex::new(None) }
    }

    /// Legacy HTTP+SSE: open the event stream and wait for its `endpoint`.
    pub async fn connect_sse(opts: HttpOptions, events: mpsc::UnboundedSender<Notification>) -> Result<Client, RpcError> {
        Self::open_sse(opts, events, SSE_SILENCE).await
    }

    async fn open_sse(opts: HttpOptions, events: mpsc::UnboundedSender<Notification>, silence: Duration) -> Result<Client, RpcError> {
        let shared = Shared::new(events);
        let mut renewed = false;
        let resp = loop {
            let req = opts.client.get(&opts.url).header("Accept", "text/event-stream").timeout(NO_END);
            let req = with_headers(req, &opts).await;
            let resp = match tokio::time::timeout(Duration::from_secs(60), req.send()).await {
                Ok(r) => r.map_err(|e| send_error(&e))?,
                Err(_) => return Err(RpcError::closed(false, "MCP SSE server did not answer")),
            };
            if resp.status().as_u16() != 401 {
                break resp;
            }
            renew(&opts, &mut renewed).await?;
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = tokio::time::timeout(Duration::from_secs(10), resp.text()).await.ok().and_then(Result::ok).unwrap_or_default();
            return Err(RpcError::new(ErrKind::Http(status), format!("HTTP {status}: {}", first_chars(&body, 300))));
        }
        let base = resp.url().clone();
        let (ep_tx, ep_rx) = oneshot::channel::<String>();
        let reader_shared = shared.clone();
        let reply_opts = opts.clone();
        let task = tokio::spawn(async move {
            let mut ep_tx = Some(ep_tx);
            let mut post_url: Option<String> = None;
            let mut parser = SseParser::default();
            let mut stream = resp.bytes_stream();
            let mut asked = false;
            loop {
                let bytes = match tokio::time::timeout(silence, stream.next()).await {
                    Ok(Some(Ok(bytes))) => bytes,
                    Err(_) if !asked => {
                        asked = true;
                        if let Some(url) = &post_url {
                            let ping = json!({ "jsonrpc": "2.0", "id": reader_shared.next_id.fetch_add(1, Ordering::Relaxed), "method": "ping" });
                            let req = with_headers(reply_opts.client.post(url).header("Content-Type", "application/json"), &reply_opts).await;
                            let _ = tokio::time::timeout(Duration::from_secs(30), req.body(ping.to_string()).send()).await;
                        }
                        continue;
                    }
                    Err(_) if reader_shared.is_awaited() => continue,
                    _ => break,
                };
                asked = false;
                for (event, data) in parser.push(&bytes) {
                    if event == "endpoint" {
                        let url = base.join(data.trim()).map(|u| u.to_string()).unwrap_or_else(|_| data.trim().to_string());
                        post_url = Some(url.clone());
                        if let Some(tx) = ep_tx.take() {
                            let _ = tx.send(url);
                        }
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(&data) else { continue };
                    for reply in reader_shared.dispatch_any(msg) {
                        if let Some(url) = &post_url {
                            let req = reply_opts.client.post(url).header("Content-Type", "application/json");
                            let req = with_headers(req, &reply_opts).await;
                            let _ = req.body(reply.to_string()).send().await;
                        }
                    }
                }
            }
            reader_shared.close("MCP SSE stream closed");
        });
        let post_url = match tokio::time::timeout(Duration::from_secs(30), ep_rx).await {
            Ok(Ok(u)) => u,
            _ => {
                task.abort();
                return Err(RpcError::closed(false, "MCP SSE server sent no endpoint event"));
            }
        };
        Ok(Client { shared, wire: Wire::Sse { opts, post_url, reader: task.abort_handle() }, protocol: Mutex::new(None) })
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    pub fn close_reason(&self) -> Option<String> {
        self.shared.close_reason.lock().unwrap().clone()
    }

    /// The last lines a stdio server wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        match &self.wire {
            Wire::Stdio { stderr, .. } => stderr.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        }
    }

    /// `initialize` + `notifications/initialized`. Returns the server's result.
    pub async fn initialize(&self, timeout: Duration) -> Result<Value, RpcError> {
        let res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "roots": { "listChanged": false } },
                    "clientInfo": { "name": "punibot", "version": crate::config::APP_VERSION },
                }),
                timeout,
            )
            .await?;
        let version = res.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION).to_string();
        *self.protocol.lock().unwrap() = Some(version);
        self.notify("notifications/initialized", json!({})).await;
        Ok(res)
    }

    pub async fn notify(&self, method: &str, params: Value) {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let _ = self.send(&msg, None, Duration::from_secs(60)).await;
    }

    /// Nobody waits for this request any more (the user pressed Stop): the server
    /// is told, so that it does not work on for nobody.
    fn abandon(&self, id: u64) {
        if self.shared.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id).is_none() {
            return;
        }
        let msg = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": "stopped" } });
        let (opts, url, sid) = match &self.wire {
            Wire::Stdio { out, .. } => {
                let _ = out.send(msg.to_string());
                return;
            }
            Wire::Sse { opts, post_url, .. } => (opts.clone(), post_url.clone(), None),
            Wire::Http { opts, session } => (opts.clone(), opts.url.clone(), session.lock().unwrap_or_else(|p| p.into_inner()).clone()),
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let req = opts.client.post(&url).header("Content-Type", "application/json").header("Accept", "application/json, text/event-stream");
        let mut req = self.http_headers(req);
        if let Some(sid) = sid {
            req = req.header("Mcp-Session-Id", sid);
        }
        runtime.spawn(async move {
            let req = with_headers(req, &opts).await;
            let _ = tokio::time::timeout(Duration::from_secs(10), req.body(msg.to_string()).send()).await;
        });
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        if self.is_closed() {
            let reason = self.close_reason().unwrap_or_else(|| "connection closed".into());
            return Err(RpcError::closed(false, reason));
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        // (A client may not take back `initialize`.)
        let mut waits = Waits(self, (method != "initialize").then_some(id));
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let work = async {
            // (`timeout` ends the call itself, and says so.)
            self.send(&msg, Some(id), timeout.saturating_add(Duration::from_secs(10))).await?;
            match rx.await {
                Ok(r) => r,
                Err(_) => Err(RpcError::closed(true, "connection closed")),
            }
        };
        let out = tokio::time::timeout(timeout, work).await;
        waits.1 = None;
        let out = match out {
            Ok(r) => r,
            Err(_) => {
                self.shared.pending.lock().unwrap().remove(&id);
                let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": "timeout" } });
                let _ = tokio::time::timeout(Duration::from_secs(3), self.send(&cancel, None, Duration::from_secs(3))).await;
                return Err(RpcError::new(ErrKind::Timeout, format!("timed out after {}s", timeout.as_secs())));
            }
        };
        if out.is_err() {
            self.shared.pending.lock().unwrap().remove(&id);
        }
        out
    }

    /// `limit`: how long the server may take, with all it streams.
    async fn send(&self, msg: &Value, id: Option<u64>, limit: Duration) -> Result<(), RpcError> {
        match &self.wire {
            Wire::Stdio { out, .. } => out.send(msg.to_string()).map_err(|_| RpcError::closed(false, "MCP server process is not running")),
            Wire::Sse { opts, post_url, .. } => {
                let mut renewed = false;
                let resp = loop {
                    let req = opts.client.post(post_url).header("Content-Type", "application/json").timeout(limit);
                    let req = self.http_headers(with_headers(req, opts).await);
                    let resp = req.body(msg.to_string()).send().await.map_err(|e| send_error(&e))?;
                    if resp.status().as_u16() != 401 {
                        break resp;
                    }
                    renew(opts, &mut renewed).await?;
                };
                let status = resp.status().as_u16();
                if !(200..300).contains(&status) {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(RpcError::new(ErrKind::Http(status), format!("HTTP {status}: {}", first_chars(&body, 300))));
                }
                Ok(())
            }
            Wire::Http { opts, session } => {
                let mut renewed = false;
                loop {
                    let mut req = opts
                        .client
                        .post(&opts.url)
                        .header("Content-Type", "application/json")
                        .header("Accept", "application/json, text/event-stream")
                        .timeout(limit);
                    req = self.http_headers(with_headers(req, opts).await);
                    let sid = session.lock().unwrap().clone();
                    if let Some(sid) = &sid {
                        req = req.header("Mcp-Session-Id", sid.as_str());
                    }
                    let resp = req.body(msg.to_string()).send().await.map_err(|e| send_error(&e))?;
                    if let Some(new_sid) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
                        *session.lock().unwrap() = Some(new_sid.to_string());
                    }
                    let status = resp.status().as_u16();
                    if status == 401 {
                        renew(opts, &mut renewed).await?;
                        continue;
                    }
                    if status == 404 && sid.is_some() {
                        *session.lock().unwrap() = None;
                        self.shared.close("MCP session terminated");
                        return Err(RpcError::new(ErrKind::SessionExpired, "MCP session terminated"));
                    }
                    if !(200..300).contains(&status) {
                        let body = resp.text().await.unwrap_or_default();
                        return Err(RpcError::new(ErrKind::Http(status), format!("HTTP {status}: {}", first_chars(&body, 300))));
                    }
                    if status == 202 || id.is_none() {
                        return Ok(());
                    }
                    let is_sse = resp
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|ct| ct.contains("text/event-stream"));
                    if is_sse {
                        let mut parser = SseParser::default();
                        let mut stream = resp.bytes_stream();
                        let want = id.unwrap();
                        while let Some(chunk) = stream.next().await {
                            let bytes = chunk.map_err(|e| RpcError::closed(true, format!("MCP HTTP stream error: {e}")))?;
                            for (_, data) in parser.push(&bytes) {
                                if self.handle_http_message(opts, &data, want).await {
                                    return Ok(());
                                }
                            }
                        }
                        if let Some((_, data)) = parser.finish() {
                            if self.handle_http_message(opts, &data, want).await {
                                return Ok(());
                            }
                        }
                        return Err(RpcError::closed(true, "MCP HTTP stream ended without a response"));
                    }
                    let text = resp.text().await.map_err(|e| RpcError::closed(true, format!("MCP HTTP read error: {e}")))?;
                    if text.trim().is_empty() {
                        return Ok(());
                    }
                    let parsed: Value = serde_json::from_str(text.trim()).map_err(|_| RpcError::closed(true, "invalid MCP HTTP response"))?;
                    for reply in self.shared.dispatch_any(parsed) {
                        self.post_reply(opts, reply).await;
                    }
                    return Ok(());
                }
            }
        }
    }

    /// Handle one message from a POST's SSE stream. True once our response
    /// has been delivered.
    async fn handle_http_message(&self, opts: &HttpOptions, data: &str, want: u64) -> bool {
        let Ok(msg) = serde_json::from_str::<Value>(data) else { return false };
        let ours = match &msg {
            Value::Array(items) => items.iter().any(|m| is_response_to(m, want)),
            m => is_response_to(m, want),
        };
        for reply in self.shared.dispatch_any(msg) {
            self.post_reply(opts, reply).await;
        }
        ours
    }

    async fn post_reply(&self, opts: &HttpOptions, reply: Value) {
        let mut req = opts.client.post(&opts.url).header("Content-Type", "application/json").header("Accept", "application/json, text/event-stream");
        req = self.http_headers(with_headers(req, opts).await);
        if let Wire::Http { session, .. } = &self.wire {
            if let Some(sid) = session.lock().unwrap().clone() {
                req = req.header("Mcp-Session-Id", sid);
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), req.body(reply.to_string()).send()).await;
    }

    fn http_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.protocol.lock().unwrap().clone() {
            Some(v) => req.header("MCP-Protocol-Version", v),
            None => req,
        }
    }
}

/// Somebody waits for the answer to a request. Dropped before it is there, the
/// request is taken back.
struct Waits<'a>(&'a Client, Option<u64>);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.1 {
            self.0.abandon(id);
        }
    }
}

fn is_response_to(msg: &Value, id: u64) -> bool {
    msg.get("method").is_none() && msg.get("id").and_then(Value::as_u64) == Some(id)
}

async fn with_headers(mut req: reqwest::RequestBuilder, opts: &HttpOptions) -> reqwest::RequestBuilder {
    let mut has_auth = false;
    for (k, v) in &opts.headers {
        has_auth |= k.eq_ignore_ascii_case("authorization");
        req = req.header(k.as_str(), v.as_str());
    }
    if !has_auth {
        if let Some(name) = &opts.oauth {
            if let Some(token) = crate::mcp_oauth::bearer(&opts.client, name, &opts.url).await {
                req = req.bearer_auth(token);
            }
        }
    }
    req
}

/// A request was answered with 401: gets a new token, so that it can be sent again
/// (once: `renewed`). Where only the sign-in service is out for a moment nobody has
/// to sign in: that is a broken connection, and those are tried again.
async fn renew(opts: &HttpOptions, renewed: &mut bool) -> Result<(), RpcError> {
    if let Some(name) = opts.oauth.as_ref().filter(|_| !*renewed) {
        *renewed = true;
        match crate::mcp_oauth::refresh_now(&opts.client, name, &opts.url).await {
            Ok(_) => return Ok(()),
            Err(e) if e.passing => {
                let why = say!(
                    "The sign-in service of this server is not working just now ({}). You are still signed in, and PUNI will try again by itself. If this goes on for long, sign out and in again.",
                    "Dịch vụ đăng nhập của máy chủ này đang trục trặc ({}). Bạn vẫn đang đăng nhập, PUNI sẽ tự thử lại. Nếu mãi không được, hãy đăng xuất rồi đăng nhập lại.",
                    e.why
                );
                return Err(RpcError::closed(false, why));
            }
            Err(_) => {}
        }
    }
    Err(RpcError::new(ErrKind::AuthRequired, "MCP server requires authorization (HTTP 401)"))
}

fn send_error(e: &reqwest::Error) -> RpcError {
    // A failed connect never reached the server; anything later might have.
    RpcError::closed(!e.is_connect(), format!("MCP HTTP error: {e}"))
}

pub fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn last_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks_and_multiline_data() {
        let mut p = SseParser::default();
        assert!(p.push(b"event: endpoint\r\ndata: /messages?sess").is_empty());
        let out = p.push(b"ion=1\r\n\r\n: comment\ndata: {\"a\":\ndata: 1}\n\n");
        assert_eq!(out, vec![("endpoint".to_string(), "/messages?session=1".to_string()), ("message".to_string(), "{\"a\":\n1}".to_string())]);
        assert!(p.push(b"data: tail").is_empty());
        assert_eq!(p.finish(), Some(("message".to_string(), "tail".to_string())));
    }

    #[test]
    fn dispatch_routes_responses_requests_and_notifications() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let shared = Shared::new(tx);
        let (otx, mut orx) = oneshot::channel();
        shared.pending.lock().unwrap().insert(7, otx);
        assert!(shared.dispatch(json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}})).is_none());
        assert_eq!(orx.try_recv().unwrap().unwrap()["ok"], true);
        let reply = shared.dispatch(json!({"jsonrpc": "2.0", "id": "p1", "method": "ping"})).unwrap();
        assert_eq!(reply, json!({"jsonrpc": "2.0", "id": "p1", "result": {}}));
        shared.dispatch(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
        assert_eq!(rx.try_recv().unwrap().0, "notifications/tools/list_changed");
        let (etx, mut erx) = oneshot::channel();
        shared.pending.lock().unwrap().insert(8, etx);
        shared.dispatch(json!({"jsonrpc": "2.0", "id": 8, "error": {"code": -32602, "message": "bad"}}));
        let e = erx.try_recv().unwrap().unwrap_err();
        assert_eq!(e.kind, ErrKind::Rpc(-32602));
    }

    /// The token has run out, and the service that renews it answers like this: the
    /// owner has to sign in again only when it was refused.
    #[tokio::test]
    async fn only_a_refused_sign_in_asks_for_another() {
        use crate::gemini_api::http::{bind, serve, Reply, Request};
        use crate::mcp_oauth::{has_credentials, logout, sign_in_of_yesterday};
        use std::sync::atomic::AtomicU16;
        let (listener, mute) = (bind("127.0.0.1", 0).await.unwrap(), bind("127.0.0.1", 0).await.unwrap());
        let base = format!("http://{}", listener.local_addr().unwrap());
        // (A service that is asked and hangs up.)
        let hangs_up = format!("http://{}/token", mute.local_addr().unwrap());
        tokio::spawn(async move { while mute.accept().await.is_ok() {} });
        let status = Arc::new(AtomicU16::new(0));
        let (says, held) = (status.clone(), Arc::new(Mutex::new(Vec::new())));
        let server = move |req: Request| {
            let (says, held) = (says.load(Ordering::SeqCst), held.clone());
            async move {
                match req.path.as_str() {
                    "/token" if says == 200 => Reply::json(200, &json!({ "access_token": "new", "expires_in": 3600 })),
                    "/token" => Reply::text(says, ""),
                    // An event stream anybody may read, but not write to.
                    "/open" => {
                        let (reply, tx) = Reply::sse();
                        let _ = tx.send(b"event: endpoint\ndata: /messages\n\n".to_vec()).await;
                        held.lock().unwrap().push(tx);
                        reply
                    }
                    _ => Reply::text(401, ""),
                }
            }
        };
        tokio::spawn(serve(listener, 1 << 20, false, server, std::future::pending::<()>()));

        for (answer, passing) in [(503, true), (500, true), (429, true), (0, true), (400, false), (401, false), (403, false), (200, false)] {
            status.store(answer, Ordering::SeqCst);
            for path in ["/mcp", "/sse", "/open"] {
                let (name, url) = (format!("renew-{answer}{path}"), format!("{base}{path}"));
                sign_in_of_yesterday(&name, &url, &if answer == 0 { hangs_up.clone() } else { format!("{base}/token") });
                let opts = HttpOptions { url: url.clone(), headers: Vec::new(), client: reqwest::Client::new(), oauth: Some(name.clone()) };
                let (events, _heard) = mpsc::unbounded_channel();
                let client = if path == "/mcp" { Ok(Client::http(opts, events)) } else { Client::open_sse(opts, events, SSE_SILENCE).await };
                let e = match client {
                    Ok(c) => c.request("ping", json!({}), Duration::from_secs(60)).await.expect_err(&name),
                    Err(e) => e,
                };
                let ends = if passing { ErrKind::Transport { sent: false } } else { ErrKind::AuthRequired };
                assert_eq!((&e.kind, e.message.contains("PUNI")), (&ends, passing), "{name}: {e}");
                assert_eq!(has_credentials(&name, &url), !matches!(answer, 400 | 401), "{name}");
                logout(&name);
            }
        }
    }

    #[tokio::test]
    async fn a_silent_event_stream_is_kept_while_an_answer_is_awaited() {
        use crate::gemini_api::http::{bind, serve, sse_event, Reply, Request};
        const SILENCE: Duration = Duration::from_millis(100);
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let url = format!("http://{}/sse", listener.local_addr().unwrap());
        let out: Arc<Mutex<Option<mpsc::Sender<Vec<u8>>>>> = Arc::default();
        // It answers no ping, and its only tool works for six silences.
        let server = move |req: Request| {
            let out = out.clone();
            async move {
                if req.method == "GET" {
                    let (reply, tx) = Reply::sse();
                    let _ = tx.send(b"event: endpoint\ndata: /messages\n\n".to_vec()).await;
                    *out.lock().unwrap() = Some(tx);
                    return reply;
                }
                let msg = req.json().unwrap_or_default();
                if msg["method"] == "work" {
                    let tx = out.lock().unwrap().clone().unwrap();
                    tokio::spawn(async move {
                        tokio::time::sleep(SILENCE * 6).await;
                        let _ = tx.send(sse_event(None, &json!({ "jsonrpc": "2.0", "id": msg["id"], "result": "done" }))).await;
                    });
                }
                Reply::text(202, "")
            }
        };
        tokio::spawn(serve(listener, 1 << 20, false, server, std::future::pending::<()>()));

        let (events, mut heard) = mpsc::unbounded_channel();
        let opts = HttpOptions { url, headers: Vec::new(), client: reqwest::Client::new(), oauth: None };
        let client = Client::open_sse(opts, events, SILENCE).await.unwrap_or_else(|e| panic!("{e}"));
        let said = client.request("work", json!({}), Duration::from_secs(60)).await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(said, "done");
        // Nobody waits any more, and there is no sign of life.
        let (what, _) = tokio::time::timeout(Duration::from_secs(60), heard.recv()).await.unwrap().unwrap();
        assert!(what == "$/closed" && client.is_closed(), "{what}");
    }
}
