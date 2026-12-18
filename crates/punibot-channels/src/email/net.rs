//! A line-oriented TCP/TLS connection shared by the IMAP and SMTP clients.

use std::future::Future;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_LINE: u64 = 1 << 20;

pub struct Conn {
    io: BufReader<Box<dyn Io>>,
    host: String,
}

async fn timed<T>(f: impl Future<Output = std::io::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(TIMEOUT, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

impl Conn {
    /// Connect; with `tls` the connection is TLS from the start.
    pub async fn open(host: &str, port: u16, tls: bool) -> Result<Conn, String> {
        let tcp = timed(TcpStream::connect((host, port))).await.map_err(|e| format!("cannot connect to {host}:{port}: {e}"))?;
        let mut c = Conn { io: BufReader::new(Box::new(tcp)), host: host.to_string() };
        if tls {
            c.upgrade().await?;
        }
        Ok(c)
    }

    /// Start TLS on the open connection (STARTTLS). Bytes the server sent
    /// before the handshake are dropped, as they must be.
    pub async fn upgrade(&mut self) -> Result<(), String> {
        let name = ServerName::try_from(self.host.clone()).map_err(|_| format!("invalid TLS host name '{}'", self.host))?;
        let dummy: Box<dyn Io> = Box::new(tokio::io::duplex(1).0);
        let inner = std::mem::replace(&mut self.io, BufReader::new(dummy)).into_inner();
        let tls = timed(crate::util::tls_connector().connect(name, inner))
            .await
            .map_err(|e| format!("TLS handshake with {} failed: {e}", self.host))?;
        self.io = BufReader::new(Box::new(tls));
        Ok(())
    }

    /// One line without its line break.
    pub async fn read_line(&mut self) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        let n = timed((&mut self.io).take(MAX_LINE).read_until(b'\n', &mut buf)).await?;
        if n == 0 {
            return Err("connection closed by the server".into());
        }
        if buf.last() != Some(&b'\n') {
            return Err(if n as u64 >= MAX_LINE { "server line too long".into() } else { "connection closed by the server".into() });
        }
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Ok(buf)
    }

    pub async fn read_exact(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut v = vec![0u8; n];
        timed(self.io.read_exact(&mut v)).await?;
        Ok(v)
    }

    pub async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        timed(async {
            self.io.write_all(data).await?;
            self.io.flush().await
        })
        .await
    }
}
