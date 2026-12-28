//! The local API server's HTTP layer: HTTP/1.1, one request per connection,
//! bodies by `Content-Length`, whole or streamed (chunked) responses, CORS.
//! Small on purpose: no web framework is linked into the exe.

use std::future::Future;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const MAX_HEAD: usize = 32 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    /// Path without the query string, percent-decoded.
    pub path: String,
    pub query: String,
    /// Header names lower-cased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The client's IP address.
    pub peer: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn query_param(&self, key: &str) -> Option<String> {
        self.query.split('&').filter_map(|kv| kv.split_once('=').or(Some((kv, "")))).find_map(|(k, v)| (decode(k) == key).then(|| decode(v)))
    }

    pub fn json(&self) -> Result<Value, String> {
        if self.body.is_empty() {
            return Ok(Value::Object(Default::default()));
        }
        serde_json::from_slice(&self.body).map_err(|e| format!("invalid JSON body: {e}"))
    }
}

pub fn decode(s: &str) -> String {
    let s = s.replace('+', " ");
    urlencoding::decode(&s).map(|c| c.into_owned()).unwrap_or(s)
}

/// What a handler answers: a whole body, or chunks sent as they come.
pub enum Reply {
    Full { status: u16, content_type: String, body: Vec<u8>, headers: Vec<(String, String)> },
    Stream { status: u16, content_type: String, rx: mpsc::Receiver<Vec<u8>> },
}

impl Reply {
    pub fn json(status: u16, body: &Value) -> Self {
        Reply::Full { status, content_type: "application/json".into(), body: body.to_string().into_bytes(), headers: Vec::new() }
    }
    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Reply::Full { status, content_type: content_type.into(), body, headers: Vec::new() }
    }
    pub fn text(status: u16, body: &str) -> Self {
        Self::bytes(status, "text/plain; charset=utf-8", body.as_bytes().to_vec())
    }
    pub fn html(body: String) -> Self {
        Self::bytes(200, "text/html; charset=utf-8", body.into_bytes())
    }
    /// A Server-Sent Events stream fed through the returned sender.
    pub fn sse() -> (Self, mpsc::Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel(64);
        (Reply::Stream { status: 200, content_type: "text/event-stream".into(), rx }, tx)
    }
    /// A newline-delimited JSON stream.
    pub fn ndjson() -> (Self, mpsc::Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel(64);
        (Reply::Stream { status: 200, content_type: "application/json".into(), rx }, tx)
    }
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        if let Reply::Full { headers, .. } = &mut self {
            headers.push((name.into(), value.into()));
        }
        self
    }
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

const CORS: &str = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, PUT, DELETE, OPTIONS, PATCH\r\nAccess-Control-Allow-Headers: Origin, Content-Type, Accept, Authorization, X-Requested-With, x-api-key, x-goog-api-key, anthropic-version, anthropic-beta\r\n";

/// Read one request. `Err(status)` is the error to answer.
///
/// All numbers in it were chosen by the client: nothing is added to them before
/// they have been compared.
pub async fn read_request<S: AsyncRead + AsyncWrite + Unpin>(sock: &mut S, max_body: usize) -> Result<Request, u16> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 16 * 1024];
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
    let mut req = Request { method: method.to_ascii_uppercase(), path: decode(path), query: query.to_string(), headers, body: Vec::new(), peer: String::new() };
    let mut body = buf.split_off(head_end + 4);
    if req.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        // Some SDKs stream uploads: read the chunks.
        let mut out = Vec::new();
        loop {
            let line_end = loop {
                if let Some(p) = body.windows(2).position(|w| w == b"\r\n") {
                    break p;
                }
                if body.len() > MAX_HEAD {
                    return Err(400);
                }
                let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
                if n == 0 {
                    return Err(400);
                }
                body.extend_from_slice(&tmp[..n]);
            };
            let size_txt = std::str::from_utf8(&body[..line_end]).map_err(|_| 400u16)?;
            let size = usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16).map_err(|_| 400u16)?;
            body.drain(..line_end + 2);
            if size == 0 {
                break;
            }
            if size > max_body.saturating_sub(out.len()) {
                return Err(413);
            }
            while body.len() < size + 2 {
                let n = sock.read(&mut tmp).await.map_err(|_| 400u16)?;
                if n == 0 {
                    return Err(400);
                }
                body.extend_from_slice(&tmp[..n]);
            }
            out.extend_from_slice(&body[..size]);
            body.drain(..size + 2);
        }
        req.body = out;
        return Ok(req);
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

/// Write a reply; streams use chunked encoding and end when the sender drops.
/// No web page may read it (see [`serve`]).
pub async fn write_reply<S: AsyncWrite + Unpin>(sock: &mut S, reply: Reply) {
    write_with(sock, reply, "").await
}

/// `more`: headers of every reply, each with its line end.
async fn write_with<S: AsyncWrite + Unpin>(sock: &mut S, reply: Reply, more: &str) {
    match reply {
        Reply::Full { status, content_type, body, headers } => {
            let mut head = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n{more}",
                reason(status),
                body.len()
            );
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        }
        Reply::Stream { status, content_type, mut rx } => {
            let head = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\n{more}\r\n",
                reason(status)
            );
            if sock.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            while let Some(chunk) = rx.recv().await {
                if chunk.is_empty() {
                    continue;
                }
                let mut frame = format!("{:x}\r\n", chunk.len()).into_bytes();
                frame.extend_from_slice(&chunk);
                frame.extend_from_slice(b"\r\n");
                if sock.write_all(&frame).await.is_err() {
                    // The client went away; dropping rx tells the producer.
                    return;
                }
                let _ = sock.flush().await;
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
        }
    }
    let _ = sock.flush().await;
}

pub async fn bind(host: &str, port: u16) -> Result<TcpListener, String> {
    TcpListener::bind((host, port)).await.map_err(|e| format!("cannot listen on {host}:{port}: {e}"))
}

/// Accept connections until `shutdown` resolves; one task per connection.
/// `OPTIONS` preflights are answered here. `pages`: scripts of any web page may
/// ask and read the answers, so the handler has to know who may.
pub async fn serve<H, F>(listener: TcpListener, max_body: usize, pages: bool, handler: H, shutdown: impl Future<Output = ()>)
where
    H: Fn(Request) -> F + Clone + Send + Sync + 'static,
    F: Future<Output = Reply> + Send + 'static,
{
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            a = listener.accept() => match a {
                Ok((mut sock, addr)) => {
                    let h = handler.clone();
                    tokio::spawn(async move {
                        let reply = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut sock, max_body)).await {
                            Ok(Ok(req)) if req.method == "OPTIONS" => Reply::bytes(204, "text/plain", Vec::new()),
                            Ok(Ok(mut req)) => {
                                req.peer = addr.ip().to_string();
                                h(req).await
                            }
                            Ok(Err(status)) => Reply::text(status, reason(status)),
                            Err(_) => Reply::text(408, "timeout"),
                        };
                        write_with(&mut sock, reply, if pages { CORS } else { "" }).await;
                        let _ = sock.shutdown().await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            _ = &mut shutdown => return,
        }
    }
}

/// One SSE event (`event:` line when named).
pub fn sse_event(event: Option<&str>, data: &Value) -> Vec<u8> {
    match event {
        Some(e) => format!("event: {e}\ndata: {data}\n\n").into_bytes(),
        None => format!("data: {data}\n\n").into_bytes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parse(raw: &[u8], max: usize) -> Result<Request, u16> {
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        client.write_all(raw).await.unwrap();
        read_request(&mut server, max).await
    }

    #[tokio::test]
    async fn parses_plain_and_chunked_bodies() {
        let r = parse(b"POST /v1/chat/completions?a=1 HTTP/1.1\r\nContent-Length: 2\r\nAuthorization: Bearer t\r\n\r\n{}", 100).await.unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str(), r.header("authorization")), ("POST", "/v1/chat/completions", Some("Bearer t")));
        assert_eq!(r.body, b"{}");
        let r = parse(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n", 100).await.unwrap();
        assert_eq!(r.body, b"abcde");
        assert_eq!(parse(b"POST / HTTP/1.1\r\nContent-Length: 500\r\n\r\n", 100).await.unwrap_err(), 413);
        // Sizes no body has: together with what is there they would begin at 0 again.
        for size in ["ffffffffffffffff", "fffffffffffffffe", "fffffffffffffffd", "7fffffffffffffff", "62"] {
            let raw = format!("POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n{size}\r\nde\r\n0\r\n\r\n");
            assert_eq!(parse(raw.as_bytes(), 100).await.unwrap_err(), 413, "{size}");
        }
        assert_eq!(parse(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1ffffffffffffffff\r\n", 100).await.unwrap_err(), 400);
        let r = parse(b"POST /v1beta/models/gemini-pro%3AgenerateContent HTTP/1.1\r\n\r\n", 100).await.unwrap();
        assert_eq!(r.path, "/v1beta/models/gemini-pro:generateContent");
    }

    #[tokio::test]
    async fn streams_chunked_and_answers_preflight() {
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve(
            listener,
            1024,
            true,
            |_req: Request| async move {
                let (reply, tx) = Reply::sse();
                tokio::spawn(async move {
                    for i in 0..3 {
                        let _ = tx.send(sse_event(None, &serde_json::json!({ "i": i }))).await;
                    }
                });
                reply
            },
            async {
                let _ = stop_rx.await;
            },
        ));
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /s HTTP/1.1\r\n\r\n").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("Transfer-Encoding: chunked") && out.contains("data: {\"i\":2}") && out.ends_with("0\r\n\r\n"), "{out}");
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"OPTIONS /v1/models HTTP/1.1\r\n\r\n").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 204") && out.contains("Access-Control-Allow-Origin: *"), "{out}");
        let _ = stop_tx.send(());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn no_page_reads_what_is_not_meant_for_pages() {
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(serve(listener, 1024, false, |_req: Request| async { Reply::text(200, "mine") }, std::future::pending()));
        for method in ["GET", "OPTIONS"] {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(format!("{method} / HTTP/1.1\r\nOrigin: https://evil.example\r\n\r\n").as_bytes()).await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            assert!(out.starts_with("HTTP/1.1 20") && !out.contains("Access-Control"), "{out}");
        }
        task.abort();
    }
}
