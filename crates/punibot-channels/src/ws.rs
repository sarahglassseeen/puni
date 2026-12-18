//! WebSocket connect shared by the gateway drivers (Discord, Slack, Feishu,
//! DingTalk, QQ, WeCom, Mochat). Goes through an HTTP proxy with a
//! `CONNECT` tunnel when the channel has `useProxy` on.

use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Open `url` (ws:// or wss://), directly or through `proxy`
/// (`http://[user:pass@]host:port`), giving up after `timeout`.
pub async fn connect(url: &str, proxy: Option<&str>, timeout: Duration) -> Result<Ws, String> {
    let attempt = async {
        let Some(proxy) = proxy else {
            return tokio_tungstenite::connect_async(url).await.map(|(ws, _)| ws).map_err(|e| e.to_string());
        };
        let stream = tunnel(proxy, url).await?;
        tokio_tungstenite::client_async_tls(url, stream).await.map(|(ws, _)| ws).map_err(|e| e.to_string())
    };
    tokio::time::timeout(timeout, attempt).await.map_err(|_| format!("connecting timed out after {} s", timeout.as_secs()))?
}

/// A TCP stream to the host of `url`, tunnelled through an HTTP proxy.
async fn tunnel(proxy: &str, url: &str) -> Result<TcpStream, String> {
    let p = reqwest::Url::parse(proxy).map_err(|e| format!("bad proxy address: {e}"))?;
    if p.scheme() != "http" {
        return Err(format!("WebSocket connections can only use an http:// proxy (the proxy is {}://)", p.scheme()));
    }
    let target = reqwest::Url::parse(url).map_err(|e| format!("bad URL: {e}"))?;
    let host = target.host_str().ok_or("the URL has no host")?;
    let port = target.port_or_known_default().unwrap_or(443);
    let proxy_host = p.host_str().ok_or("the proxy address has no host")?;
    let mut sock = TcpStream::connect((proxy_host, p.port_or_known_default().unwrap_or(80)))
        .await
        .map_err(|e| format!("cannot reach the proxy: {e}"))?;
    let mut req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if !p.username().is_empty() {
        let decode = |s: &str| urlencoding::decode(s).map(|c| c.into_owned()).unwrap_or_else(|_| s.to_string());
        let creds = format!("{}:{}", decode(p.username()), decode(p.password().unwrap_or("")));
        req.push_str(&format!("Proxy-Authorization: Basic {}\r\n", base64::engine::general_purpose::STANDARD.encode(creds)));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes()).await.map_err(|e| format!("proxy: {e}"))?;
    // Read the proxy's answer up to the blank line.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            return Err("proxy: answer too long".into());
        }
        if sock.read(&mut byte).await.map_err(|e| format!("proxy: {e}"))? == 0 {
            return Err("proxy closed the connection".into());
        }
        head.push(byte[0]);
    }
    let answer = String::from_utf8_lossy(&head);
    let status_line = answer.lines().next().unwrap_or("");
    if status_line.split_whitespace().nth(1) != Some("200") {
        return Err(format!("proxy refused the tunnel: {status_line}"));
    }
    Ok(sock)
}
