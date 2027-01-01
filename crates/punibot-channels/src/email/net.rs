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
/// A mail goes over the line in pieces of this size, each with its own time.
const PIECE: usize = 1 << 16;

pub struct Conn {
    io: BufReader<Box<dyn Io>>,
    host: String,
    /// How long a line may take to come.
    pub patience: Duration,
}

async fn within<T>(time: Duration, f: impl Future<Output = std::io::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(time, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

async fn timed<T>(f: impl Future<Output = std::io::Result<T>>) -> Result<T, String> {
    within(TIMEOUT, f).await
}

impl Conn {
    /// Connect; with `tls` the connection is TLS from the start.
    pub async fn open(host: &str, port: u16, tls: bool) -> Result<Conn, String> {
        let tcp = timed(TcpStream::connect((host, port))).await.map_err(|e| format!("cannot connect to {host}:{port}: {e}"))?;
        let mut c = Conn { io: BufReader::new(Box::new(tcp)), host: host.to_string(), patience: TIMEOUT };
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
        let n = within(self.patience, (&mut self.io).take(MAX_LINE).read_until(b'\n', &mut buf)).await?;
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

    /// `n` bytes. As long as something comes they have the time so many need on a
    /// slow line; when nothing comes for a minute it is over.
    pub async fn read_exact(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut v = vec![0u8; n];
        let end = tokio::time::Instant::now() + crate::util::time_for(n as u64);
        for piece in v.chunks_mut(PIECE) {
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            within(TIMEOUT.min(left), self.io.read_exact(piece)).await?;
        }
        Ok(v)
    }

    /// The same for what goes out.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let end = tokio::time::Instant::now() + crate::util::time_for(data.len() as u64);
        for piece in data.chunks(PIECE) {
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            within(TIMEOUT.min(left), self.io.write_all(piece)).await?;
        }
        timed(self.io.flush()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mail that takes minutes comes all the same, as long as it comes; and one
    /// that stops coming is not waited for.
    #[tokio::test(start_paused = true)]
    async fn a_slow_mail_has_its_time() {
        let (ours, mut theirs) = tokio::io::duplex(PIECE);
        let mut c = Conn { io: BufReader::new(Box::new(ours)), host: String::new(), patience: TIMEOUT };
        tokio::spawn(async move {
            for _ in 0..16 {
                tokio::time::sleep(Duration::from_secs(4)).await;
                let _ = theirs.write_all(&[7; PIECE / 2]).await;
            }
            std::future::pending::<()>().await;
        });
        let began = tokio::time::Instant::now();
        assert_eq!(c.read_exact(8 * PIECE).await.map(|v| v.len()), Ok(8 * PIECE));
        assert_eq!(began.elapsed().as_secs(), 64, "more than a minute in all");
        assert_eq!(c.read_exact(PIECE).await, Err("timed out".into()));
        assert_eq!(began.elapsed().as_secs(), 124);
    }
}
