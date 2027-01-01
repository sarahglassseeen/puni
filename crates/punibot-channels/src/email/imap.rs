//! A small IMAP4rev1 client (RFC 3501 subset): what polling a mailbox needs.

use base64::Engine;

use super::net::Conn;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// Network trouble or an unexpected reply: retry later.
    Net(String),
    /// The server refused the credentials: retrying will not help.
    Auth(String),
    /// It refused the login for another reason, or does not say why.
    Refused(String),
    /// The server answered NO/BAD to a command.
    Server(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Net(e) | Error::Server(e) => f.write_str(e),
            Error::Auth(e) | Error::Refused(e) => write!(f, "IMAP login failed: {e}"),
        }
    }
}

impl From<String> for Error {
    fn from(e: String) -> Self {
        Error::Net(e)
    }
}

/// One response line; literals (`{n}` + bytes) are replaced by `{}` in
/// `text` and kept in `literals`.
#[derive(Debug, Default, Clone)]
pub struct Line {
    pub text: String,
    pub literals: Vec<Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct Reply {
    /// Untagged lines without the leading `* `.
    pub lines: Vec<Line>,
    /// OK, NO or BAD.
    pub status: String,
    pub text: String,
}

impl Reply {
    pub fn ok(&self) -> bool {
        self.status == "OK"
    }
}

pub enum Arg<'a> {
    Atom(&'a str),
    /// Sent quoted, or as a literal when it holds non-ASCII or line breaks.
    Str(&'a str),
}

/// No mail is read whole that is larger than this.
pub const MAX_LITERAL: usize = 64 << 20;

/// `{n}` (or `{n+}`) at the end of a line: (position of `{`, n).
pub fn literal_len(s: &str) -> Option<(usize, usize)> {
    let body = s.strip_suffix('}')?;
    let open = body.rfind('{')?;
    let n = body[open + 1..].trim_end_matches('+');
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((open, n.parse().ok()?))
}

pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn needs_literal(s: &str) -> bool {
    s.bytes().any(|b| !(0x20..0x7f).contains(&b))
}

/// Mailbox names travel in modified UTF-7 (RFC 3501 5.1.3).
pub fn encode_mailbox(name: &str) -> String {
    let engine = base64::engine::GeneralPurpose::new(&base64::alphabet::IMAP_MUTF7, base64::engine::general_purpose::NO_PAD);
    let mut out = String::new();
    let mut run: Vec<u16> = Vec::new();
    let flush = |run: &mut Vec<u16>, out: &mut String| {
        if !run.is_empty() {
            let bytes: Vec<u8> = run.iter().flat_map(|u| u.to_be_bytes()).collect();
            out.push('&');
            out.push_str(&engine.encode(bytes));
            out.push('-');
            run.clear();
        }
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut run, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            run.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The message bytes of a FETCH reply for `uid` (the first literal).
pub fn fetched_body(lines: &[Line], uid: &str) -> Option<Vec<u8>> {
    let fetches: Vec<&Line> = lines.iter().filter(|l| l.text.to_ascii_uppercase().contains(" FETCH ") && !l.literals.is_empty()).collect();
    let uid_re = regex::Regex::new(r"(?i)\bUID\s+(\d+)").ok()?;
    let own = fetches.iter().find(|l| uid_re.captures(&l.text).is_some_and(|c| &c[1] == uid));
    own.or(fetches.first()).and_then(|l| l.literals.iter().max_by_key(|b| b.len()).cloned())
}

/// Where a mailbox stands when it is opened.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Opened {
    pub uidvalidity: Option<u32>,
    /// The UID the next message will get. Some servers leave it out here
    /// ([`Imap::uidnext`]).
    pub uidnext: Option<u32>,
}

/// `4 FETCH (UID 12 RFC822.SIZE 4827)` → 4827.
fn size_in(line: &str) -> Option<u64> {
    let up = line.to_ascii_uppercase();
    let (_, value) = up.split_once("RFC822.SIZE ")?;
    value.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// `STATUS "INBOX" (UIDNEXT 4392)` → 4392.
fn status_uidnext(line: &str) -> Option<u32> {
    let up = line.to_ascii_uppercase();
    // From the end: the mailbox may be called anything.
    let (_, value) = up.strip_prefix("STATUS ")?.rsplit_once("UIDNEXT ")?;
    value.trim_end_matches(')').trim().parse().ok()
}

/// `* OK [CODE value]` → value.
fn resp_code(lines: &[Line], code: &str) -> Option<String> {
    let pat = format!("[{code} ");
    lines.iter().find_map(|l| {
        let up = l.text.to_ascii_uppercase();
        let i = up.find(&pat)?;
        let rest = &l.text[i + pat.len()..];
        Some(rest[..rest.find(']')?].trim().to_string())
    })
}

/// What the server's answer to a login means that it refused. Wrong credentials
/// end the channel, so they have to be named: a login is refused as well when too
/// many programs read the mailbox, or have asked too often, and that passes.
fn refusal(text: &str) -> Error {
    let says = |words: &str| regex::Regex::new(&format!("(?i){words}")).is_ok_and(|re| re.is_match(text));
    if says(r"\[(?:unavailable|inuse|limit)\]|temporar|\bconnections\b") {
        return Error::Server(format!("IMAP login: {text}"));
    }
    // (Exchange: "User is authenticated but not connected".)
    let credentials = says(r"password|credential|authenticat(?:ion|e\b)");
    if credentials && !says(r"\btoo many\b|\blimit|\brate\b|\blater\b|\bbusy\b|\bexceed|try again") {
        return Error::Auth(text.to_string());
    }
    Error::Refused(text.to_string())
}

pub struct Imap {
    c: Conn,
    tag: u32,
    pub caps: Vec<String>,
    /// `None` until UID STORE was tried; `Some(false)` uses sequence numbers.
    uid_store: Option<bool>,
}

impl Imap {
    /// Connect, read the greeting, and use STARTTLS when the connection is
    /// not TLS yet and the server offers it.
    pub async fn connect(host: &str, port: u16, ssl: bool) -> Result<Imap, Error> {
        let c = Conn::open(host, port, ssl).await?;
        let mut im = Imap { c, tag: 0, caps: Vec::new(), uid_store: None };
        let greeting = im.read_line().await?;
        if greeting.text.to_ascii_uppercase().starts_with("* BYE") {
            return Err(Error::Net(format!("IMAP server refused the connection: {}", greeting.text)));
        }
        im.capability().await?;
        if !ssl && im.has("STARTTLS") {
            let r = im.cmd(&[Arg::Atom("STARTTLS")]).await?;
            if !r.ok() {
                return Err(Error::Server(format!("STARTTLS failed: {}", r.text)));
            }
            im.c.upgrade().await?;
            im.capability().await?;
        }
        Ok(im)
    }

    pub fn has(&self, cap: &str) -> bool {
        self.caps.iter().any(|c| c.eq_ignore_ascii_case(cap))
    }

    async fn read_line(&mut self) -> Result<Line, Error> {
        let mut line = Line::default();
        loop {
            let raw = self.c.read_line().await?;
            let s = String::from_utf8_lossy(&raw).into_owned();
            match literal_len(&s) {
                Some((open, n)) => {
                    if n > MAX_LITERAL {
                        return Err(Error::Net(format!("IMAP literal too large ({n} bytes)")));
                    }
                    line.text.push_str(&s[..open]);
                    line.text.push_str("{}");
                    line.literals.push(self.c.read_exact(n).await?);
                }
                None => {
                    line.text.push_str(&s);
                    return Ok(line);
                }
            }
        }
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("A{:04}", self.tag)
    }

    /// Wait for the server's `+` (continuation request).
    async fn wait_continue(&mut self, tag: &str) -> Result<(), Error> {
        loop {
            let l = self.read_line().await?;
            if l.text.starts_with('+') {
                return Ok(());
            }
            if l.text.starts_with(tag) {
                return Err(Error::Server(l.text[tag.len()..].trim().to_string()));
            }
        }
    }

    async fn read_reply(&mut self, tag: &str) -> Result<Reply, Error> {
        let mut reply = Reply::default();
        loop {
            let l = self.read_line().await?;
            if let Some(rest) = l.text.strip_prefix(tag).and_then(|r| r.strip_prefix(' ')) {
                let (status, text) = rest.split_once(' ').unwrap_or((rest, ""));
                reply.status = status.to_ascii_uppercase();
                reply.text = text.to_string();
                return Ok(reply);
            }
            if let Some(rest) = l.text.strip_prefix("* ") {
                reply.lines.push(Line { text: rest.to_string(), literals: l.literals });
            }
        }
    }

    pub async fn cmd(&mut self, args: &[Arg<'_>]) -> Result<Reply, Error> {
        let tag = self.next_tag();
        let mut buf = tag.clone().into_bytes();
        for a in args {
            buf.push(b' ');
            match a {
                Arg::Atom(s) => buf.extend_from_slice(s.as_bytes()),
                Arg::Str(s) if needs_literal(s) => {
                    buf.extend_from_slice(format!("{{{}}}\r\n", s.len()).as_bytes());
                    self.c.write(&buf).await?;
                    buf.clear();
                    self.wait_continue(&tag).await?;
                    buf.extend_from_slice(s.as_bytes());
                }
                Arg::Str(s) => buf.extend_from_slice(quote(s).as_bytes()),
            }
        }
        buf.extend_from_slice(b"\r\n");
        self.c.write(&buf).await?;
        self.read_reply(&tag).await
    }

    pub async fn capability(&mut self) -> Result<(), Error> {
        let r = self.cmd(&[Arg::Atom("CAPABILITY")]).await?;
        if let Some(l) = r.lines.iter().find(|l| l.text.to_ascii_uppercase().starts_with("CAPABILITY ")) {
            self.caps = l.text.split_whitespace().skip(1).map(|s| s.to_ascii_uppercase()).collect();
        }
        Ok(())
    }

    /// LOGIN, or AUTHENTICATE PLAIN when the server disabled LOGIN.
    pub async fn login(&mut self, user: &str, pass: &str) -> Result<(), Error> {
        let r = if self.has("LOGINDISABLED") {
            if !self.has("AUTH=PLAIN") {
                return Err(Error::Auth("the server allows neither LOGIN nor AUTHENTICATE PLAIN on this connection".into()));
            }
            let tag = self.next_tag();
            self.c.write(format!("{tag} AUTHENTICATE PLAIN\r\n").as_bytes()).await?;
            self.wait_continue(&tag).await.map_err(|e| match e {
                Error::Server(text) => refusal(&text),
                e => e,
            })?;
            let token = base64::engine::general_purpose::STANDARD.encode(format!("\0{user}\0{pass}"));
            self.c.write(format!("{token}\r\n").as_bytes()).await?;
            self.read_reply(&tag).await?
        } else {
            self.cmd(&[Arg::Atom("LOGIN"), Arg::Str(user), Arg::Str(pass)]).await?
        };
        if r.ok() {
            // Capabilities often change after login (MOVE, UIDPLUS, …).
            self.capability().await?;
            return Ok(());
        }
        Err(refusal(if r.text.is_empty() { &r.status } else { &r.text }))
    }

    /// SELECT (or EXAMINE, read-only).
    pub async fn select(&mut self, mailbox: &str, read_only: bool) -> Result<Opened, Error> {
        let name = encode_mailbox(mailbox);
        let r = self.cmd(&[Arg::Atom(if read_only { "EXAMINE" } else { "SELECT" }), Arg::Str(&name)]).await?;
        if !r.ok() {
            return Err(Error::Server(format!("mailbox '{mailbox}' cannot be opened: {}", r.text)));
        }
        let number = |code: &str| -> Option<u32> { resp_code(&r.lines, code)?.parse().ok() };
        Ok(Opened { uidvalidity: number("UIDVALIDITY"), uidnext: number("UIDNEXT") })
    }

    /// The UID the next message will get, asked for by itself.
    pub async fn uidnext(&mut self, mailbox: &str) -> Result<Option<u32>, Error> {
        let name = encode_mailbox(mailbox);
        let r = self.cmd(&[Arg::Atom("STATUS"), Arg::Str(&name), Arg::Atom("(UIDNEXT)")]).await?;
        Ok(r.lines.iter().find_map(|l| status_uidnext(&l.text)))
    }

    pub async fn uid_search(&mut self, criteria: &str) -> Result<Vec<String>, Error> {
        let r = self.cmd(&[Arg::Atom("UID SEARCH"), Arg::Atom(criteria)]).await?;
        if !r.ok() {
            return Err(Error::Server(format!("UID SEARCH failed: {}", r.text)));
        }
        Ok(r.lines
            .iter()
            .filter(|l| l.text.to_ascii_uppercase().starts_with("SEARCH"))
            .flat_map(|l| l.text.split_whitespace().skip(1).filter(|t| t.bytes().all(|b| b.is_ascii_digit())).map(str::to_string))
            .collect())
    }

    /// The bytes of `item` (`BODY.PEEK[HEADER]`, `BODY.PEEK[]`) of one message.
    pub async fn uid_fetch(&mut self, uid: &str, item: &str) -> Result<Option<Vec<u8>>, Error> {
        let r = self.cmd(&[Arg::Atom("UID FETCH"), Arg::Atom(uid), Arg::Atom(&format!("({item})"))]).await?;
        if !r.ok() {
            return Ok(None);
        }
        Ok(fetched_body(&r.lines, uid))
    }

    /// How many bytes a message has, where the server tells.
    pub async fn uid_size(&mut self, uid: &str) -> Result<Option<u64>, Error> {
        let r = self.cmd(&[Arg::Atom("UID FETCH"), Arg::Atom(uid), Arg::Atom("(RFC822.SIZE)")]).await?;
        Ok(r.lines.iter().find_map(|l| size_in(&l.text)))
    }

    /// Add a flag by UID; servers that refuse UID STORE get a sequence STORE.
    pub async fn uid_store_flag(&mut self, uid: &str, flag: &str) -> Result<bool, Error> {
        if self.uid_store != Some(false) {
            let r = self.cmd(&[Arg::Atom("UID STORE"), Arg::Atom(uid), Arg::Atom("+FLAGS"), Arg::Atom(&format!("({flag})"))]).await?;
            if r.ok() {
                self.uid_store = Some(true);
                return Ok(true);
            }
            self.uid_store = Some(false);
        }
        let r = self.cmd(&[Arg::Atom("SEARCH UID"), Arg::Atom(uid)]).await?;
        let seq = r
            .lines
            .iter()
            .filter(|l| l.text.to_ascii_uppercase().starts_with("SEARCH"))
            .find_map(|l| l.text.split_whitespace().nth(1).map(str::to_string));
        let Some(seq) = seq else { return Ok(false) };
        let r = self.cmd(&[Arg::Atom("STORE"), Arg::Atom(&seq), Arg::Atom("+FLAGS"), Arg::Atom(&format!("({flag})"))]).await?;
        Ok(r.ok())
    }

    pub async fn uid_copy_or_move(&mut self, verb: &str, uid: &str, mailbox: &str) -> Result<bool, Error> {
        let name = encode_mailbox(mailbox);
        Ok(self.cmd(&[Arg::Atom(&format!("UID {verb}")), Arg::Atom(uid), Arg::Str(&name)]).await?.ok())
    }

    pub async fn uid_expunge(&mut self, uid: &str) -> Result<bool, Error> {
        Ok(self.cmd(&[Arg::Atom("UID EXPUNGE"), Arg::Atom(uid)]).await?.ok())
    }

    pub async fn expunge(&mut self) -> Result<bool, Error> {
        Ok(self.cmd(&[Arg::Atom("EXPUNGE")]).await?.ok())
    }

    pub async fn logout(mut self) {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.cmd(&[Arg::Atom("LOGOUT")])).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_quoting() {
        assert_eq!(literal_len("* 1 FETCH (UID 5 BODY[] {342}").map(|x| x.1), Some(342));
        assert_eq!(literal_len("A1 LOGIN {5+}"), Some((9, 5)));
        assert_eq!(literal_len("* OK done"), None);
        assert_eq!(literal_len("* OK {x}"), None);
        assert_eq!(quote(r#"pa"ss\word"#), r#""pa\"ss\\word""#);
        assert!(needs_literal("mật khẩu"));
        assert!(!needs_literal("secret pw"));
    }

    /// What servers really say.
    #[test]
    fn only_named_credentials_count_as_wrong() {
        for text in [
            "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
            "[AUTHENTICATIONFAILED] Authentication failed.",
            "[ALERT] Application-specific password required: https://support.google.com/accounts/answer/185833 (Failure)",
            "[AUTHENTICATIONFAILED] Application password is REQUIRED. Generate one in the settings",
            "LOGIN Login error or password error",
            "AUTHENTICATE failed.",
        ] {
            assert_eq!(refusal(text), Error::Auth(text.into()));
        }
        for text in [
            "[ALERT] Too many simultaneous connections. (Failure)",
            "[ALERT] Maximum number of connections from user+IP exceeded",
            "[UNAVAILABLE] Temporary authentication failure.",
            "[LIMIT] Login refused",
        ] {
            assert_eq!(refusal(text), Error::Server(format!("IMAP login: {text}")));
        }
        for text in [
            "LOGIN failed.",
            "[ALERT] Please log in via your web browser: https://support.google.com/mail/accounts/answer/78754 (Failure)",
            "[ALERT] Account exceeded command or bandwidth limits. (Failure)",
            "User is authenticated but not connected.",
            "Authentication failed: too many login attempts, please try again later",
            "Login fail. Account is abnormal, password is incorrect, login frequency limited, or system is busy",
            "NO",
        ] {
            assert_eq!(refusal(text), Error::Refused(text.into()));
        }
    }

    #[test]
    fn mailbox_names_use_modified_utf7() {
        assert_eq!(encode_mailbox("INBOX"), "INBOX");
        assert_eq!(encode_mailbox("A&B"), "A&-B");
        assert_eq!(encode_mailbox("~peter/mail/台北/日本語"), "~peter/mail/&U,BTFw-/&ZeVnLIqe-");
    }

    #[test]
    fn fetch_reply_picks_the_right_literal() {
        let lines = vec![
            Line { text: "3 FETCH (FLAGS (\\Seen))".into(), literals: vec![] },
            Line { text: "4 FETCH (UID 9 BODY[] {})".into(), literals: vec![b"other".to_vec()] },
            Line { text: "5 FETCH (UID 12 BODY[] {})".into(), literals: vec![b"mine".to_vec()] },
        ];
        assert_eq!(fetched_body(&lines, "12").as_deref(), Some(&b"mine"[..]));
        assert_eq!(fetched_body(&lines, "77").as_deref(), Some(&b"other"[..]));
        assert_eq!(fetched_body(&lines[..1], "12"), None);
        let ok = vec![Line { text: "OK [UIDVALIDITY 3857529045] UIDs valid".into(), literals: vec![] }];
        assert_eq!(resp_code(&ok, "UIDVALIDITY").as_deref(), Some("3857529045"));
        assert_eq!(status_uidnext("STATUS \"INBOX\" (UIDNEXT 4392)"), Some(4392));
        assert_eq!(status_uidnext("STATUS \"uidnext 5 (UIDNEXT 6)\" (UIDNEXT 7)"), Some(7));
        assert_eq!(status_uidnext("STATUS INBOX (MESSAGES 3)"), None);
        assert_eq!(size_in("4 FETCH (UID 12 RFC822.SIZE 4827)"), Some(4827));
        assert_eq!(size_in("4 FETCH (rfc822.size 73400320 UID 12)"), Some(73_400_320));
        assert_eq!(size_in("4 FETCH (UID 12 BODY[] {})"), None);
    }
}
