//! Small HTTP listener for channels that receive webhooks (MS Teams, Linear).
//!
//! HTTP/1.1, one request per connection (`Connection: close`), bodies only
//! with `Content-Length` (no chunked uploads), a size limit on headers and
//! body. The platform reaches it through a public HTTPS URL that the user
//! sets up (tunnel or reverse proxy); TLS is not handled here.

use std::future::Future;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

const MAX_HEAD: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Time a handler gets before the connection is dropped.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    /// Path without the query string.
    pub path: String,
    /// Raw query string (without `?`).
    pub query: String,
    /// Header names lower-cased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// First value of a query parameter (percent-decoded, `+` as space).
    pub fn query_param(&self, key: &str) -> Option<String> {
        self.query.split('&').filter_map(|kv| kv.split_once('=').or(Some((kv, "")))).find_map(|(k, v)| {
            (decode(k) == key).then(|| decode(v))
        })
    }
}

fn decode(s: &str) -> String {
    let s = s.replace('+', " ");
    urlencoding::decode(&s).map(|c| c.into_owned()).unwrap_or(s)
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self { status, content_type, body: body.into() }
    }
    pub fn json(status: u16, body: &Value) -> Self {
        Self::new(status, "application/json", body.to_string())
    }
    pub fn text(status: u16, body: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", body)
    }
    pub fn html(status: u16, body: String) -> Self {
        Self::new(status, "text/html; charset=utf-8", body)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
            self.status,
            reason(self.status),
            self.content_type,
            self.body.len()
        )
        .into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Read one request. `Err(status)` is the error response to send.
pub async fn read_request<S: AsyncRead + AsyncWrite + Unpin>(sock: &mut S, max_body: usize) -> Result<Request, u16> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEAD {
            return Err(431);
        }
        let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    if head_end > MAX_HEAD {
        return Err(431);
    }
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| 400u16)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target, version) = (first.next().unwrap_or(""), first.next().unwrap_or(""), first.next().unwrap_or(""));
    if method.is_empty() || !target.starts_with('/') || !version.starts_with("HTTP/1.") {
        return Err(400);
    }
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').ok_or(400u16)?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut req = Request { method: method.to_string(), path: path.to_string(), query: query.to_string(), headers, body: Vec::new() };
    if req.header("transfer-encoding").is_some() {
        return Err(411);
    }
    let len = match req.header("content-length") {
        Some(v) => v.parse::<usize>().map_err(|_| 400u16)?,
        None => 0,
    };
    if len > max_body {
        return Err(413);
    }
    if len > 0 && req.header("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
        let _ = sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
    }
    let mut body = buf.split_off(head_end + 4);
    while body.len() < len {
        let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    req.body = body;
    Ok(req)
}

/// Bind `host:port` (fails when the port is taken).
pub async fn bind(host: &str, port: u16) -> Result<TcpListener, String> {
    TcpListener::bind((host, port)).await.map_err(|e| format!("Cannot listen on {host}:{port}: {e}"))
}

/// The same for a channel that starts: while it cannot be done this goes on for three
/// seconds, since the listener that was there before may just be closing.
pub async fn bind_again(host: &str, port: u16) -> Result<TcpListener, String> {
    for _ in 0..12 {
        if let Ok(listener) = bind(host, port).await {
            return Ok(listener);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bind(host, port).await
}

/// Accept connections until `shutdown` resolves; one task per connection.
pub async fn serve<H, F>(listener: TcpListener, max_body: usize, handler: H, shutdown: impl Future<Output = ()>)
where
    H: Fn(Request) -> F + Clone + Send + Sync + 'static,
    F: Future<Output = Response> + Send + 'static,
{
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            a = listener.accept() => match a {
                Ok((mut sock, _)) => {
                    let h = handler.clone();
                    tokio::spawn(async move {
                        let resp = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut sock, max_body)).await {
                            Ok(Ok(req)) => match tokio::time::timeout(HANDLER_TIMEOUT, h(req)).await {
                                Ok(r) => r,
                                Err(_) => Response::text(503, "timeout"),
                            },
                            Ok(Err(status)) => Response::text(status, reason(status)),
                            Err(_) => Response::text(408, "timeout"),
                        };
                        let _ = sock.write_all(&resp.to_bytes()).await;
                        let _ = sock.shutdown().await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            _ = &mut shutdown => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use punibot_core::channels::{async_trait, register_driver, Channel, ChannelContext, ChannelFactory, ChannelState, Outbound, SendError, Stop};
    use punibot_core::config::Config;
    use serde_json::json;
    use std::sync::Arc;

    async fn parse(raw: &[u8], max: usize) -> Result<Request, u16> {
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        client.write_all(raw).await.unwrap();
        read_request(&mut server, max).await
    }

    #[tokio::test]
    async fn parses_request_line_headers_and_body() {
        let r = parse(b"POST /api/messages?a=1&b=x%20y HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\nAuthorization: Bearer t\r\n\r\nhello", 100).await.unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.path, "/api/messages");
        assert_eq!(r.query_param("b").as_deref(), Some("x y"));
        assert_eq!(r.header("AUTHORIZATION"), Some("Bearer t"));
        assert_eq!(r.body, b"hello");
    }

    #[tokio::test]
    async fn rejects_large_bodies_bad_lines_and_chunked() {
        assert_eq!(parse(b"POST / HTTP/1.1\r\nContent-Length: 500\r\n\r\n", 100).await.unwrap_err(), 413);
        assert_eq!(parse(b"garbage\r\n\r\n", 100).await.unwrap_err(), 400);
        assert_eq!(parse(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n", 100).await.unwrap_err(), 411);
        assert_eq!(parse(b"POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n", 100).await.unwrap_err(), 400);
        let big = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD + 10));
        assert_eq!(parse(big.as_bytes(), 100).await.unwrap_err(), 431);
    }

    #[tokio::test]
    async fn truncated_body_is_an_error() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        client.write_all(b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc").await.unwrap();
        drop(client);
        assert_eq!(read_request(&mut server, 100).await.unwrap_err(), 400);
    }

    #[tokio::test]
    async fn serves_until_shutdown() {
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve(listener, 1024, |req: Request| async move { Response::text(200, &req.path) }, async {
            let _ = rx.await;
        }));
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /ping HTTP/1.1\r\n\r\n").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 200 OK"), "{out}");
        assert!(out.ends_with("/ping"));
        let _ = tx.send(());
        task.await.unwrap();
        // The port is free again.
        assert!(bind("127.0.0.1", port).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_port_that_is_taken_is_tried_again() {
        let old = bind("127.0.0.1", 0).await.unwrap();
        let port = old.local_addr().unwrap().port();
        assert!(bind("127.0.0.1", port).await.is_err());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(old);
        });
        let from = tokio::time::Instant::now();
        let new = bind_again("127.0.0.1", port).await.unwrap();
        assert!(from.elapsed() >= Duration::from_secs(1));
        // Another program's stays taken, and that is said.
        let e = bind_again("127.0.0.1", port).await.unwrap_err();
        assert!(e.starts_with(&format!("Cannot listen on 127.0.0.1:{port}: ")), "{e}");
        assert!(from.elapsed() < Duration::from_secs(8));
        drop(new);
    }

    /// Listens as Teams and Linear do, in a task of its own, but tries once.
    struct Hook(ChannelContext);

    #[async_trait]
    impl Channel for Hook {
        async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
            let listener = bind("127.0.0.1", self.0.int("port", 0) as u16).await?;
            let mut s2 = stop.clone();
            tokio::spawn(serve(listener, 1024, |req: Request| async move { Response::text(200, &req.path) }, async move { s2.wait().await }));
            self.0.set_connected(None);
            stop.wait().await;
            Ok(())
        }
        async fn send(&self, _msg: &Outbound) -> Result<(), SendError> {
            Ok(())
        }
    }

    struct Hooks;

    #[async_trait]
    impl ChannelFactory for Hooks {
        fn name(&self) -> &'static str {
            "hook"
        }
        fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
            Ok(Arc::new(Hook(ctx)))
        }
        async fn verify(&self, _ctx: &ChannelContext) -> Result<String, String> {
            Ok(String::new())
        }
    }

    /// A changed setting is saved while the channel listens. (One worker stands for
    /// "the other one is busy": there every save left the channel dead.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_saved_channel_finds_its_port_free() {
        register_driver(Arc::new(Hooks));
        let root = std::env::temp_dir().join(format!("puni-hook-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let state = punibot_core::state::AppState::new(Config::default(), punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        for n in 0..10 {
            let mut cfg = Config::default();
            cfg.channels.insert("hook".into(), json!({ "enabled": true, "port": port, "n": n }));
            let st = state.clone();
            tokio::spawn(async move { st.channels.sync_channel(&st, &cfg, "hook").await }).await.unwrap();
            let mut now = state.channels.status("hook").await;
            for _ in 0..400 {
                if now.state != ChannelState::Starting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                now = state.channels.status("hook").await;
            }
            assert_eq!((now.state, now.error), (ChannelState::Running, None), "save {n}");
        }
        state.channels.stop_all().await;
    }
}
