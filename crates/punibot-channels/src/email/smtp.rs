//! A small SMTP submission client: implicit TLS or STARTTLS, EHLO, AUTH
//! PLAIN/LOGIN, one message, QUIT.

use base64::Engine;

use super::net::Conn;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// Network trouble or a 4xx reply: retry later.
    Temp(String),
    /// Credentials refused.
    Auth(String),
    /// A 5xx reply or a missing feature: retrying will not help.
    Fatal(String),
    /// The server has the whole mail, but did not say whether it takes it.
    Unknown(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Temp(e) | Error::Fatal(e) | Error::Unknown(e) => f.write_str(e),
            Error::Auth(e) => write!(f, "SMTP login failed: {e}"),
        }
    }
}

impl From<String> for Error {
    fn from(e: String) -> Self {
        Error::Temp(e)
    }
}

fn b64(s: impl AsRef<[u8]>) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

/// Normalise line breaks to CRLF and double leading dots (RFC 5321 4.5.2).
/// The result ends with CRLF; the caller adds the final `.` line.
pub fn dot_stuff(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    let mut at_line_start = true;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if at_line_start && b == b'.' {
            out.push(b'.');
        }
        match b {
            b'\r' if data.get(i + 1) == Some(&b'\n') => {
                out.extend_from_slice(b"\r\n");
                i += 1;
                at_line_start = true;
            }
            b'\r' | b'\n' => {
                out.extend_from_slice(b"\r\n");
                at_line_start = true;
            }
            _ => {
                out.push(b);
                at_line_start = false;
            }
        }
        i += 1;
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// The host name sent with EHLO.
fn helo_name() -> String {
    let n = std::env::var("COMPUTERNAME").unwrap_or_default().to_ascii_lowercase();
    if !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') { n } else { "localhost".into() }
}

pub struct Smtp {
    c: Conn,
    ext: Vec<String>,
}

impl Smtp {
    /// Connect and greet. `ssl`: implicit TLS; `starttls`: upgrade after
    /// EHLO (required).
    pub async fn connect(host: &str, port: u16, ssl: bool, starttls: bool) -> Result<Smtp, Error> {
        let c = Conn::open(host, port, ssl).await?;
        let mut s = Smtp { c, ext: Vec::new() };
        let (code, text) = s.reply().await?;
        if code != 220 {
            return Err(classify(code, &format!("SMTP greeting: {text}")));
        }
        s.ehlo().await?;
        if starttls && !ssl {
            if !s.has("STARTTLS") {
                return Err(Error::Fatal("the SMTP server does not offer STARTTLS (try smtpUseSsl with port 465)".into()));
            }
            s.expect("STARTTLS", &[220]).await?;
            s.c.upgrade().await?;
            s.ehlo().await?;
        }
        Ok(s)
    }

    fn has(&self, ext: &str) -> bool {
        self.ext.iter().any(|e| e.split_whitespace().next().is_some_and(|w| w.eq_ignore_ascii_case(ext)))
    }

    fn auth_mechs(&self) -> Vec<String> {
        self.ext
            .iter()
            .filter_map(|e| {
                let up = e.to_ascii_uppercase();
                up.strip_prefix("AUTH ").or_else(|| up.strip_prefix("AUTH=")).map(|m| m.to_string())
            })
            .flat_map(|m| m.split_whitespace().map(str::to_string).collect::<Vec<_>>())
            .collect()
    }

    /// A reply: (code, text of all lines).
    async fn reply(&mut self) -> Result<(u16, String), Error> {
        let mut text = Vec::new();
        loop {
            let raw = self.c.read_line().await?;
            let line = String::from_utf8_lossy(&raw).into_owned();
            let code: u16 = line.get(..3).and_then(|c| c.parse().ok()).ok_or_else(|| Error::Temp(format!("bad SMTP reply: {line}")))?;
            text.push(line.get(4..).unwrap_or("").to_string());
            if line.as_bytes().get(3) != Some(&b'-') {
                return Ok((code, text.join("\n")));
            }
        }
    }

    async fn send_line(&mut self, line: &str) -> Result<(u16, String), Error> {
        self.c.write(format!("{line}\r\n").as_bytes()).await?;
        self.reply().await
    }

    async fn expect(&mut self, line: &str, ok: &[u16]) -> Result<String, Error> {
        let (code, text) = self.send_line(line).await?;
        if ok.contains(&code) {
            return Ok(text);
        }
        let verb = line.split([' ', ':']).next().unwrap_or(line);
        Err(classify(code, &format!("{verb}: {code} {text}")))
    }

    async fn ehlo(&mut self) -> Result<(), Error> {
        let name = helo_name();
        let (code, text) = self.send_line(&format!("EHLO {name}")).await?;
        if code == 250 {
            self.ext = text.lines().skip(1).map(str::to_string).collect();
            return Ok(());
        }
        self.ext.clear();
        self.expect(&format!("HELO {name}"), &[250]).await.map(|_| ())
    }

    pub async fn login(&mut self, user: &str, pass: &str) -> Result<(), Error> {
        if user.is_empty() {
            return Ok(());
        }
        let mechs = self.auth_mechs();
        let auth_err = |code: u16, text: String| if code == 535 || code == 534 || code == 530 { Error::Auth(text) } else { classify(code, &text) };
        if mechs.iter().any(|m| m == "PLAIN") {
            let (code, text) = self.send_line(&format!("AUTH PLAIN {}", b64(format!("\0{user}\0{pass}")))).await?;
            return if code == 235 { Ok(()) } else { Err(auth_err(code, format!("{code} {text}"))) };
        }
        if mechs.iter().any(|m| m == "LOGIN") {
            for (step, expect) in [("AUTH LOGIN".to_string(), 334), (b64(user), 334), (b64(pass), 235)] {
                let (code, text) = self.send_line(&step).await?;
                if code != expect {
                    return Err(auth_err(code, format!("{code} {text}")));
                }
            }
            return Ok(());
        }
        Err(Error::Fatal("the SMTP server offers no supported login method (AUTH PLAIN or LOGIN)".into()))
    }

    /// Send one message (already formatted, any line breaks).
    pub async fn send(&mut self, from: &str, to: &[String], data: &[u8]) -> Result<(), Error> {
        self.expect(&format!("MAIL FROM:<{from}>"), &[250]).await?;
        for rcpt in to {
            self.expect(&format!("RCPT TO:<{rcpt}>"), &[250, 251]).await?;
        }
        self.expect("DATA", &[354]).await?;
        let mut body = dot_stuff(data);
        body.extend_from_slice(b".\r\n");
        self.c.write(&body).await?;
        // Servers look through a mail before they take it, which can take minutes
        // (RFC 5321, 4.5.3.2.6). Sent again because of that it would come twice.
        self.c.patience = std::time::Duration::from_secs(300);
        let (code, text) = self.reply().await.map_err(|e| Error::Unknown(e.to_string()))?;
        if code != 250 {
            return Err(classify(code, &format!("message refused: {code} {text}")));
        }
        Ok(())
    }

    pub async fn quit(mut self) {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.send_line("QUIT")).await;
    }
}

fn classify(code: u16, text: &str) -> Error {
    if (400..500).contains(&code) { Error::Temp(text.to_string()) } else { Error::Fatal(text.to_string()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_stuffing_and_line_breaks() {
        assert_eq!(dot_stuff(b"hi\n.\n..x\r\nend"), b"hi\r\n..\r\n...x\r\nend\r\n".to_vec());
        assert_eq!(dot_stuff(b".start\r\n"), b"..start\r\n".to_vec());
        assert_eq!(dot_stuff(b"a.b\rc"), b"a.b\r\nc\r\n".to_vec());
        assert_eq!(dot_stuff(b""), b"\r\n".to_vec());
    }
}
