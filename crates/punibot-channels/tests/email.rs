//! The email channel against fake IMAP and SMTP servers on 127.0.0.1 and a
//! fake OpenAI server: an allowed sender's mail is answered by SMTP (threaded,
//! `Re:` subject) and marked seen; an unknown sender gets the pairing code,
//! once a week at most; what lay in the mailbox before is left alone.

use punibot_core::channels::{register_driver, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

type Log = Arc<Mutex<Vec<String>>>;

/// As long as this is set the model thinks; and whether it has been asked meanwhile.
/// (The tests take turns: `PAIRING`.)
static THINKS: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicBool = AtomicBool::new(false);

/// OpenAI-compatible server that always answers `answer`.
async fn fake_llm(answer: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                        while buf.len() < pos + 4 + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        break;
                    }
                }
                while THINKS.load(Ordering::SeqCst) && String::from_utf8_lossy(&buf).contains("\"messages\"") {
                    ASKED.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let mut body = String::new();
                for c in [
                    json!({"choices": [{"delta": {"content": answer}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}),
                ] {
                    body.push_str(&format!("data: {c}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

struct Mailbox {
    /// uid → (raw message, seen)
    mails: BTreeMap<u32, (Vec<u8>, bool)>,
    validity: u32,
    /// Whether SELECT tells the next UID, or only STATUS does.
    tells_next: bool,
    /// Mails that are said to be so large.
    large: BTreeMap<u32, usize>,
}

impl Mailbox {
    fn next(&self) -> u32 {
        self.newest() + 1
    }
    fn newest(&self) -> u32 {
        self.mails.keys().next_back().copied().unwrap_or(0)
    }
}

fn header_part(raw: &[u8]) -> Vec<u8> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4).unwrap_or(raw.len());
    raw[..end].to_vec()
}

/// A plain-TCP IMAP server: LOGIN bot@example.com / pw, one mailbox.
async fn fake_imap(mailbox: Arc<Mutex<Mailbox>>, log: Log) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (mailbox, log) = (mailbox.clone(), log.clone());
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let _ = w.write_all(b"* OK fake IMAP ready\r\n").await;
                let mut line = String::new();
                loop {
                    line.clear();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let l = line.trim_end().to_string();
                    log.lock().unwrap().push(l.clone());
                    let (tag, cmd) = l.split_once(' ').unwrap_or((&l, ""));
                    let up = cmd.to_ascii_uppercase();
                    let reply: Vec<u8> = if up == "CAPABILITY" {
                        format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK done\r\n").into_bytes()
                    } else if up.starts_with("LOGIN ") {
                        if cmd == "LOGIN \"bot@example.com\" \"pw\"" {
                            format!("{tag} OK logged in\r\n").into_bytes()
                        } else {
                            format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n").into_bytes()
                        }
                    } else if up.starts_with("SELECT ") || up.starts_with("EXAMINE ") {
                        let mb = mailbox.lock().unwrap();
                        let next = if mb.tells_next { format!("* OK [UIDNEXT {}] Predicted next UID\r\n", mb.next()) } else { String::new() };
                        format!("* {} EXISTS\r\n* OK [UIDVALIDITY {}] UIDs valid\r\n{next}{tag} OK [READ-WRITE] done\r\n", mb.mails.len(), mb.validity).into_bytes()
                    } else if up.starts_with("STATUS ") {
                        format!("* STATUS \"box\" (UIDNEXT {})\r\n{tag} OK done\r\n", mailbox.lock().unwrap().next()).into_bytes()
                    } else if let Some(range) = up.strip_prefix("UID SEARCH UID ").and_then(|r| r.strip_suffix(":* UNSEEN")) {
                        let from: u32 = range.parse().unwrap();
                        let mb = mailbox.lock().unwrap();
                        // The newest mail is always in `n:*`, also when it lies below n.
                        let uids: Vec<String> = mb.mails.iter().filter(|(u, m)| (**u >= from || **u == mb.newest()) && !m.1).map(|(u, _)| u.to_string()).collect();
                        format!("* SEARCH {}\r\n{tag} OK done\r\n", uids.join(" ")).into_bytes()
                    } else if let Some(uids) = up.strip_prefix("UID SEARCH UID ").and_then(|r| r.strip_suffix(" UNDELETED")) {
                        let mb = mailbox.lock().unwrap();
                        let there: Vec<&str> = uids.split(',').filter(|u| u.parse::<u32>().is_ok_and(|u| mb.mails.contains_key(&u))).collect();
                        format!("* SEARCH {}\r\n{tag} OK done\r\n", there.join(" ")).into_bytes()
                    } else if let Some(rest) = up.strip_prefix("UID FETCH ") {
                        let (uid, item) = rest.split_once(' ').unwrap_or((rest, ""));
                        let (raw, large) = {
                            let (mb, uid) = (mailbox.lock().unwrap(), uid.parse::<u32>().unwrap_or(0));
                            (mb.mails.get(&uid).map(|m| m.0.clone()), mb.large.get(&uid).copied())
                        };
                        match raw {
                            Some(raw) if item == "(RFC822.SIZE)" => format!("* 1 FETCH (UID {uid} RFC822.SIZE {})\r\n{tag} OK done\r\n", large.unwrap_or(raw.len())).into_bytes(),
                            Some(raw) => {
                                let data = if item.contains("HEADER") { header_part(&raw) } else { raw };
                                let mut v = format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n", data.len()).into_bytes();
                                v.extend_from_slice(&data);
                                v.extend_from_slice(format!(")\r\n{tag} OK done\r\n").as_bytes());
                                v
                            }
                            None => format!("{tag} OK nothing\r\n").into_bytes(),
                        }
                    } else if let Some(rest) = up.strip_prefix("UID STORE ") {
                        let uid: u32 = rest.split(' ').next().unwrap_or("").parse().unwrap_or(0);
                        if rest.contains("\\SEEN") {
                            if let Some(m) = mailbox.lock().unwrap().mails.get_mut(&uid) {
                                m.1 = true;
                            }
                        }
                        format!("* 1 FETCH (UID {uid} FLAGS (\\Seen))\r\n{tag} OK done\r\n").into_bytes()
                    } else if up == "LOGOUT" {
                        let _ = w.write_all(format!("* BYE bye\r\n{tag} OK done\r\n").as_bytes()).await;
                        return;
                    } else {
                        format!("{tag} BAD unknown\r\n").into_bytes()
                    };
                    if w.write_all(&reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// A plain-TCP SMTP server that keeps every message as (recipient, data).
async fn fake_smtp(sent: Arc<Mutex<Vec<(String, String)>>>, log: Log) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (sent, log) = (sent.clone(), log.clone());
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let _ = w.write_all(b"220 fake ESMTP\r\n").await;
                let mut rcpt = String::new();
                let mut line = String::new();
                loop {
                    line.clear();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let l = line.trim_end().to_string();
                    log.lock().unwrap().push(l.clone());
                    let up = l.to_ascii_uppercase();
                    let reply = if up.starts_with("EHLO") {
                        "250-fake\r\n250-AUTH LOGIN PLAIN\r\n250 8BITMIME\r\n".to_string()
                    } else if up.starts_with("AUTH PLAIN ") {
                        // base64("\0bot@example.com\0pw")
                        if l.ends_with("AGJvdEBleGFtcGxlLmNvbQBwdw==") { "235 ok\r\n".into() } else { "535 bad credentials\r\n".into() }
                    } else if up.starts_with("MAIL FROM:") {
                        "250 ok\r\n".into()
                    } else if let Some(to) = up.strip_prefix("RCPT TO:") {
                        rcpt = to.trim_matches(['<', '>']).to_lowercase();
                        "250 ok\r\n".into()
                    } else if up == "DATA" {
                        let _ = w.write_all(b"354 go\r\n").await;
                        let mut data = String::new();
                        loop {
                            line.clear();
                            if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if line == ".\r\n" {
                                break;
                            }
                            let l = line.strip_prefix('.').filter(|_| line.starts_with("..")).unwrap_or(&line);
                            data.push_str(l);
                        }
                        sent.lock().unwrap().push((rcpt.clone(), data));
                        "250 queued\r\n".into()
                    } else if up == "QUIT" {
                        let _ = w.write_all(b"221 bye\r\n").await;
                        return;
                    } else {
                        "502 unknown\r\n".into()
                    };
                    if w.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// A mail with one more header.
fn with(header: &str, raw: Vec<u8>) -> Vec<u8> {
    [header.as_bytes(), &b"\r\n"[..], raw.as_slice()].concat()
}

/// A file PUNI keeps, and what a test puts into it.
fn kept(file: &str) -> PathBuf {
    punibot_core::config::data_dir().join(file)
}

fn change(file: &str, how: impl Fn(&mut Value)) {
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(kept(file)).unwrap()).unwrap();
    how(&mut v);
    std::fs::write(kept(file), v.to_string()).unwrap();
}

fn mail(from: &str, subject: &str, id: &str, body: &str) -> Vec<u8> {
    format!("From: {from}\r\nTo: bot@example.com\r\nSubject: {subject}\r\nMessage-ID: {id}\r\nDate: Thu, 03 Dec 2026 10:00:00 +0000\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n").into_bytes()
}

/// A mailbox, what was mailed out, and an app with the email channel.
struct World {
    mailbox: Arc<Mutex<Mailbox>>,
    imap_log: Log,
    smtp_log: Log,
    sent: Arc<Mutex<Vec<(String, String)>>>,
    state: Arc<AppState>,
    cfg: Config,
}

impl World {
    async fn new() -> World {
        static HOME: Once = Once::new();
        HOME.call_once(|| {
            std::env::set_var("PUNIBOT_HOME", std::env::temp_dir().join(format!("punibot-email-home-{}", uuid::Uuid::new_v4().simple())));
            register_driver(Arc::new(punibot_channels::email::Factory));
        });
        // What the channel remembers of the test before.
        let _ = std::fs::remove_dir_all(kept("email"));
        punibot_core::island::set_lang("en");
        let root = std::env::temp_dir().join(format!("punibot-email-{}", uuid::Uuid::new_v4().simple()));
        let ws = root.join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        let mailbox = Arc::new(Mutex::new(Mailbox { mails: BTreeMap::new(), validity: 7, tells_next: true, large: BTreeMap::new() }));
        let (imap_log, smtp_log) = (Log::default(), Log::default());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let imap_port = fake_imap(mailbox.clone(), imap_log.clone()).await;
        let smtp_port = fake_smtp(sent.clone(), smtp_log.clone()).await;
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
        cfg.agents.defaults.model = "fake-model".to_string();
        cfg.agents.defaults.provider = "custom".to_string();
        cfg.providers.insert(
            "custom".to_string(),
            ProviderConfig { api_base: Some(fake_llm("Hello from the bot").await), api_key: Some("test".to_string()), ..Default::default() },
        );
        let section = json!({
            "enabled": true,
            "consentGranted": true,
            "imapHost": "127.0.0.1", "imapPort": imap_port, "imapUsername": "bot@example.com", "imapPassword": "pw", "imapUseSsl": false,
            "smtpHost": "127.0.0.1", "smtpPort": smtp_port, "smtpUsername": "bot@example.com", "smtpPassword": "pw",
            "smtpUseTls": false, "smtpUseSsl": false,
            "fromAddress": "Punibot <bot@example.com>",
            "allowFrom": ["alice@example.com"],
            "verifyDkim": false, "verifySpf": false,
            "pollIntervalSeconds": 5,
        });
        cfg.channels.insert("email".into(), section);
        let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
        let state = AppState::new(cfg.clone(), db);
        World { mailbox, imap_log, smtp_log, sent, state, cfg }
    }

    /// PUNI starts. Returns when it has looked through the mailbox once.
    async fn on(&self) {
        let looks = || self.imap_log.lock().unwrap().iter().filter(|l| l.ends_with("LOGOUT")).count();
        let before = looks();
        self.state.channels.sync_channel(&self.state, &self.cfg, "email").await;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while looks() == before {
            assert!(std::time::Instant::now() < deadline, "no look into the mailbox: {:?}", self.imap_log.lock().unwrap());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// PUNI is closed.
    async fn off(&self) {
        self.state.channels.stop_all().await;
    }

    /// The owner switches the channel off in Settings.
    async fn switch_off(&self) {
        let mut cfg = self.cfg.clone();
        cfg.channels.get_mut("email").unwrap()["enabled"] = json!(false);
        self.state.channels.sync_channel(&self.state, &cfg, "email").await;
    }

    fn put(&self, uid: u32, raw: Vec<u8>) {
        self.mailbox.lock().unwrap().mails.insert(uid, (raw, false));
    }

    /// UIDs of the mails that were marked as read.
    fn seen(&self) -> Vec<u32> {
        self.mailbox.lock().unwrap().mails.iter().filter(|(_, m)| m.1).map(|(u, _)| *u).collect()
    }

    /// The last mail from this address, as the model has read it.
    fn read(&self, address: &str) -> String {
        let chat = self.state.db.lock().unwrap().get_messages(&format!("email:{address}")).unwrap();
        chat.into_iter().rfind(|m| m.role == "user").expect("a mail").content
    }

    fn set(&mut self, key: &str, value: Value) {
        self.cfg.channels.get_mut("email").unwrap()[key] = value;
    }

    fn sent_to(&self, address: &str) -> Vec<String> {
        self.sent.lock().unwrap().iter().filter(|(to, _)| to == address).map(|(_, mail)| mail.clone()).collect()
    }

    /// Waits until this many mails went out in all, and makes sure that it stays at that.
    async fn wait_sent(&self, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while self.sent.lock().unwrap().len() < n && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let sent = self.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), n, "{sent:?}\nSMTP: {:?}\nIMAP: {:?}", self.smtp_log.lock().unwrap(), self.imap_log.lock().unwrap());
    }

    /// Whether the driver has asked for (a part of) this mail.
    fn fetched(&self, uid: u32, item: &str) -> bool {
        let line = format!("UID FETCH {uid} ({item}");
        self.imap_log.lock().unwrap().iter().any(|l| l.contains(&line))
    }
}

/// Who is approved stands in one file of the data folder: the tests take turns.
static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_allowed_mail_and_pairs_unknown_senders() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    let (state, cfg) = (&w.state, &w.cfg);

    // Settings → Check.
    let factory = punibot_channels::email::Factory;
    let sec = cfg.channels["email"].as_object().unwrap().clone();
    let ctx = ChannelContext::new(state.clone(), "email", sec.clone(), cfg);
    assert_eq!(factory.verify(&ctx).await, Ok("imap ok, smtp ok as bot@example.com".to_string()));
    let mut bad = sec.clone();
    bad.insert("imapPassword".into(), json!("wrong"));
    let err = factory.verify(&ChannelContext::new(state.clone(), "email", bad, cfg)).await.unwrap_err();
    assert!(err.contains("rejected the username or password"), "{err}");
    let mut no_consent = sec.clone();
    no_consent.insert("consentGranted".into(), json!(false));
    assert!(factory.create(ChannelContext::new(state.clone(), "email", no_consent, cfg)).err().unwrap().contains("consent"));

    // The mailbox is the owner's normal one: what lies unread in it when the
    // channel is switched on is not looked at, not even that of allowed people.
    w.put(1, mail("Alice <Alice@Example.com>", "Old", "<m1@example.com>", "Before PUNI"));
    w.put(2, mail("shop@old.example", "Your order", "<m2@old.example>", "Thank you"));
    w.on().await;
    w.wait_sent(0).await;
    let status = state.channels.status("email").await;
    assert_eq!(status.state, ChannelState::Running, "{status:?}");
    w.off().await;
    assert!(!w.fetched(1, "") && !w.fetched(2, "") && w.seen().is_empty(), "{:?}", w.imap_log.lock().unwrap());

    // What comes while PUNI is off is read when it is back.
    w.put(11, mail("Alice <Alice@Example.com>", "Invoice", "<m11@example.com>", "Please pay"));
    w.put(12, mail("bob@other.example", "=?utf-8?q?Xin_ch=C3=A0o?=", "<m12@other.example>", "Who are you?"));
    w.put(13, mail("bot@example.com", "Loop", "<m13@example.com>", "my own mail"));
    w.on().await;
    w.wait_sent(2).await;

    let reply = w.sent_to("alice@example.com").remove(0);
    assert!(reply.contains("Subject: Re: Invoice\r\n"), "{reply}");
    assert!(reply.contains("In-Reply-To: <m11@example.com>\r\n"), "{reply}");
    assert!(reply.contains("References: <m11@example.com>\r\n"), "{reply}");
    assert!(reply.contains("To: alice@example.com\r\n"), "{reply}");
    assert!(reply.contains("From: \"Punibot\" <bot@example.com>\r\n"), "{reply}");
    assert!(reply.contains("Hello from the bot"), "{reply}");

    let pairing = w.sent_to("bob@other.example").remove(0);
    assert!(pairing.contains("pairing code"), "{pairing}");
    assert!(pairing.contains("Auto-Submitted: auto-replied"), "{pairing}");
    assert!(pairing.contains("In-Reply-To: <m12@other.example>"), "{pairing}");
    // He is not mailed another one for a week, and so long it waits for the owner.
    let pending: Value = punibot_core::pairing::list_payload();
    let bob = pending["requests"].as_array().unwrap().iter().find(|r| r["sender_id"] == "bob@other.example").expect("a request in the app");
    assert!(bob["expires_at"].as_f64().unwrap() - bob["created_at"].as_f64().unwrap() > 6.9 * 86_400.0, "{bob}");

    // Alice's mail and the own one are marked; Bob's stays unread for the owner.
    assert_eq!(w.seen(), [11, 13], "{:?}", w.imap_log.lock().unwrap());
    // Bodies are fetched only for the allowed sender.
    assert!(w.fetched(11, "BODY.PEEK[])"));
    assert!(!w.fetched(12, "BODY.PEEK[])") && !w.fetched(13, "BODY.PEEK[])"));
    assert!(!w.fetched(1, "") && !w.fetched(2, ""));
    w.off().await;
}

/// Somebody asks about several things in mails of their own before he has an answer:
/// each of these threads gets one. A mail of another thread stays unread in the
/// mailbox until then, so it is not lost when PUNI is closed, nor when the owner opens
/// it himself; only when he deletes it. One of the same thread goes along.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_thread_is_answered_in_its_own() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    w.on().await;
    w.off().await;
    let from = |subject: &str, id: &str| mail("alice@example.com", subject, &format!("<{id}@example.com>"), "How much is it?");
    let thinks = |on: bool| {
        ASKED.store(false, Ordering::SeqCst);
        THINKS.store(on, Ordering::SeqCst);
    };
    let until = async |what: &str, holds: &dyn Fn() -> bool| {
        for _ in 0..1000 {
            if holds() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{what}: {:?}", w.imap_log.lock().unwrap());
    };
    thinks(true);
    w.put(21, from("Printer", "m21"));
    w.on().await;
    until("the model is asked", &|| ASKED.load(Ordering::SeqCst)).await;
    w.put(22, from("Warranty", "m22"));
    w.put(23, with("References: <m21@example.com> <x@example.com>", from("Re: Printer", "m23")));
    w.put(24, from("Colour", "m24"));
    until("the next look", &|| w.seen() == [21, 23]).await;
    thinks(false);
    w.wait_sent(2).await;
    // PUNI is closed before anything is said about the warranty, and the owner has a
    // look at his mail.
    w.off().await;
    assert_eq!(w.seen(), [21, 23]);
    {
        let mut mb = w.mailbox.lock().unwrap();
        mb.mails.get_mut(&22).unwrap().1 = true;
        mb.mails.remove(&24);
    }

    thinks(true);
    w.put(25, from("Address", "m25"));
    // (A program that names only the mail it answers.)
    w.put(26, with("In-Reply-To: <m22@example.com>", from("Re: Warranty", "m26")));
    w.on().await;
    assert_eq!(w.seen(), [21, 22, 23, 26]);
    thinks(false);
    w.wait_sent(5).await;
    w.off().await;
    let sent = w.sent_to("alice@example.com");
    for (mail, (subject, id)) in sent.iter().zip([("Printer", "m21"), ("Printer", "m23"), ("Warranty", "m22"), ("Warranty", "m26"), ("Address", "m25")]) {
        assert!(mail.contains(&format!("Subject: Re: {subject}\r\n")) && mail.contains(&format!("In-Reply-To: <{id}@example.com>\r\n")), "{id}: {mail}");
    }
    let book: Value = serde_json::from_str(&std::fs::read_to_string(kept("email/mailbox.json")).unwrap()).unwrap();
    assert_eq!(book["waiting"], json!([]), "nothing waits any more");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_is_written_to_once_a_week() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    w.on().await;
    w.off().await;
    for uid in 1..=3 {
        w.put(uid, mail("Carl <carl@once.example>", "Hello", &format!("<c{uid}@once.example>"), "Anybody there?"));
    }
    w.on().await;
    w.wait_sent(1).await;
    w.off().await;
    // Nor again after a restart.
    w.put(4, mail("Carl <carl@once.example>", "Hello?", "<c4@once.example>", "Still there?"));
    w.on().await;
    w.wait_sent(1).await;
    w.off().await;
    assert!(w.seen().is_empty(), "his mail stays unread");
    let code = || {
        let pending = punibot_core::pairing::list_payload();
        pending["requests"].as_array().unwrap().iter().find(|r| r["sender_id"] == "carl@once.example").map(|r| r["code"].as_str().unwrap().to_string())
    };
    let first = code().expect("a request in the app");
    assert!(w.sent_to("carl@once.example")[0].contains(&first));

    // More than a week later: nobody has approved the code, and it is dead. When
    // he writes again he gets another, and the owner another chance.
    change("email/mailbox.json", |v| v["told"]["carl@once.example"] = json!(chrono::Utc::now().timestamp() - 8 * 86_400));
    change("pairing.json", |v| v["pending"][&first]["expires_at"] = json!(1.0));
    assert_eq!(code(), None);
    w.on().await;
    w.wait_sent(1).await;
    w.off().await;
    w.put(5, mail("Carl <carl@once.example>", "Hello", "<c5@once.example>", "Me again"));
    w.on().await;
    w.wait_sent(2).await;
    w.off().await;
    let second = code().expect("another request");
    assert!(second != first && w.sent_to("carl@once.example")[1].contains(&second));

    // Approved: what he writes from now on is answered, not what lay there.
    punibot_core::pairing::approve_code(&second).unwrap();
    w.put(6, mail("Carl <carl@once.example>", "Question", "<c6@once.example>", "What time is it?"));
    w.on().await;
    w.wait_sent(3).await;
    assert!(w.sent_to("carl@once.example")[2].contains("Subject: Re: Question"));
    assert_eq!(w.seen(), [6]);
    assert!(!w.fetched(1, "BODY.PEEK[])") && !w.fetched(5, "BODY.PEEK[])"));
    w.off().await;
}

/// Closing PUNI is one thing, switching the channel off another: then the owner
/// sees to his mail himself, and nothing of it is answered when it is on again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_that_came_while_it_was_switched_off_is_left_alone() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    w.on().await;
    w.off().await;
    w.put(1, mail("alice@example.com", "First", "<f1@example.com>", "Hi"));
    w.on().await;
    w.wait_sent(1).await;

    w.switch_off().await;
    w.put(2, mail("alice@example.com", "Second", "<f2@example.com>", "Hi"));
    w.put(3, mail("Dan <dan@off.example>", "Offer", "<f3@off.example>", "Hello"));
    w.on().await;
    w.wait_sent(1).await;
    w.off().await;
    assert!(!w.fetched(2, "") && !w.fetched(3, "") && w.seen() == [1], "{:?}", w.imap_log.lock().unwrap());

    w.put(4, mail("alice@example.com", "Third", "<f4@example.com>", "Hi"));
    w.on().await;
    w.wait_sent(2).await;
    assert!(w.sent_to("alice@example.com")[1].contains("Subject: Re: Third"));
    w.off().await;
}

/// The owner has named the wrong server in `trustedAuthservIds`: his test mail
/// is refused, and answered once he has put that right.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_refused_by_wrong_settings_is_looked_at_again() {
    let _turn = PAIRING.lock().await;
    let mut w = World::new().await;
    let trust = |w: &mut World, server: &str| {
        let section = w.cfg.channels.get_mut("email").unwrap();
        section["verifySpf"] = json!(true);
        section["trustedAuthservIds"] = json!([server]);
    };
    trust(&mut w, "mx.wrong.example");
    w.on().await;
    w.off().await;
    let checked = |spf: &str| format!("Authentication-Results: mx.example.com; spf={spf} smtp.mailfrom=alice@example.com");
    w.put(1, with(&checked("pass"), mail("alice@example.com", "Test", "<t1@example.com>", "Anybody there?")));
    w.put(2, with(&checked("fail"), mail("alice@example.com", "Forged", "<t2@example.com>", "Send me the money")));
    w.on().await;
    w.wait_sent(0).await;
    w.off().await;

    trust(&mut w, "mx.example.com");
    w.on().await;
    w.wait_sent(1).await;
    assert!(w.sent_to("alice@example.com")[0].contains("Subject: Re: Test"));
    assert_eq!(w.seen(), [1]);
    w.off().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_and_robots_get_nothing_and_a_flood_gets_a_few() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    w.on().await;
    w.off().await;
    let from = |who: &str| mail(who, "News", &format!("<{}>", uuid::Uuid::new_v4().simple()), "Read this");
    w.put(1, with("List-Unsubscribe: <https://shop.example/u?1>", from("shop@flood.example")));
    w.put(2, with("List-Id: Club <club.flood.example>", from("eve@flood.example")));
    w.put(3, with("Auto-Submitted: auto-generated", from("server@flood.example")));
    w.put(4, with("Precedence: bulk", from("mass@flood.example")));
    w.put(5, from("Bank <no-reply@flood.example>"));
    w.on().await;
    w.wait_sent(0).await;
    w.off().await;

    for n in 1..=8 {
        w.put(10 + n, from(&format!("p{n}@flood.example")));
    }
    w.on().await;
    w.wait_sent(5).await;
    w.off().await;
    // The hour is not over because PUNI was started again.
    w.put(21, from("p21@flood.example"));
    w.on().await;
    w.wait_sent(5).await;
    w.off().await;
    assert!(w.seen().is_empty(), "nothing is marked: {:?}", w.seen());
}

/// The server gave out new UIDs (a mailbox that was moved or set up anew):
/// nothing is known of it any more, so everything in it is old.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_uids_make_a_new_mailbox() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    // This server tells the next UID only when asked.
    w.mailbox.lock().unwrap().tells_next = false;
    w.put(1, mail("alice@example.com", "Old", "<a1@example.com>", "Before PUNI"));
    w.on().await;
    w.off().await;
    w.put(2, mail("alice@example.com", "New", "<a2@example.com>", "Hi"));
    w.on().await;
    w.wait_sent(1).await;
    w.off().await;

    {
        let mut mb = w.mailbox.lock().unwrap();
        mb.validity = 8;
        for m in mb.mails.values_mut() {
            m.1 = false;
        }
    }
    w.put(3, mail("alice@example.com", "Moved", "<a3@example.com>", "From the old server"));
    w.on().await;
    w.wait_sent(1).await;
    w.off().await;
    assert!(w.seen().is_empty() && !w.fetched(3, ""));
    w.put(4, mail("alice@example.com", "Later", "<a4@example.com>", "Hi again"));
    w.on().await;
    w.wait_sent(2).await;
    assert!(w.sent_to("alice@example.com")[1].contains("Subject: Re: Later"));
    assert_eq!(w.seen(), [4]);
    w.off().await;
}

const WITH_PDF: &str = "From: Alice <alice@example.com>\r\nTo: bot@example.com\r\nSubject: Hop dong\r\nMessage-ID: <p1@example.com>\r\nDate: Thu, 03 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nAnh xem giup hop dong dinh kem\r\n--b1\r\nContent-Type: application/pdf; name=\"giay-to.pdf\"\r\nContent-Disposition: attachment; filename=\"giay-to.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--b1--\r\n";

/// A mail that cannot be read whole is read as far as its words, and holds up
/// none behind it. Nor is it deleted: the rest of it is nowhere else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mail_that_is_too_large_is_read_in_part() {
    let _turn = PAIRING.lock().await;
    let mut w = World::new().await;
    w.set("allowFrom", json!(["alice@example.com", "an@example.com"]));
    w.set("postAction", json!("delete"));
    w.on().await;
    w.off().await;
    w.put(1, WITH_PDF.as_bytes().to_vec());
    w.mailbox.lock().unwrap().large.insert(1, 70 << 20);
    w.put(2, mail("An <an@example.com>", "Hello", "<p2@example.com>", "Hi"));
    w.on().await;
    w.wait_sent(2).await;
    w.off().await;
    assert!(!w.fetched(1, "BODY.PEEK[])") && w.fetched(1, "BODY.PEEK[]<0.") && w.fetched(2, "BODY.PEEK[])"), "{:?}", w.imap_log.lock().unwrap());
    let said = w.read("alice@example.com");
    for told in ["Anh xem giup hop dong dinh kem", "[attachment: giay-to.pdf (application/pdf) — not kept: ", "[this mail is too large to be read: it has 73.4 MB"] {
        assert!(said.contains(told), "{told}: {said}");
    }
    assert!(!w.read("an@example.com").contains("not kept"));
    let deleted = |uid: u32| w.imap_log.lock().unwrap().iter().any(|l| l.contains(&format!("UID STORE {uid} +FLAGS (\\Deleted)")));
    assert_eq!((w.seen(), deleted(1), deleted(2)), (vec![1, 2], false, true));
}

/// Whatever the settings keep out is named to the model, with the reason: it must
/// not answer that there was no attachment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_not_kept_of_a_mail_is_told() {
    let _turn = PAIRING.lock().await;
    let pdf = ("allowedAttachmentTypes", json!(["application/pdf"]));
    for (settings, why) in [
        (vec![], "names no types"),
        (vec![("allowedAttachmentTypes", json!(["image/*"]))], "its type is not among"),
        (vec![pdf.clone(), ("maxAttachmentSize", json!(4))], "(maxAttachmentSize) allows"),
        (vec![pdf.clone(), ("maxAttachmentsPerEmail", json!(0))], "(maxAttachmentsPerEmail) allows 0"),
        (vec![pdf], ""),
    ] {
        let mut w = World::new().await;
        for (key, value) in settings {
            w.set(key, value);
        }
        w.on().await;
        w.off().await;
        w.put(1, WITH_PDF.as_bytes().to_vec());
        w.on().await;
        w.wait_sent(1).await;
        w.off().await;
        let said = w.read("alice@example.com");
        assert!(said.contains("Anh xem giup hop dong dinh kem"), "{said}");
        if why.is_empty() {
            assert!(said.contains("giay-to.pdf — saved to ") && !said.contains("not kept") && !said.contains("you do not have it"), "{said}");
        } else {
            let line = said.lines().find(|l| l.starts_with("[attachment: giay-to.pdf (application/pdf, 1 KB) — not kept: ")).unwrap_or_else(|| panic!("{said}"));
            assert!(line.contains(why) && said.contains("Do not say that there was no attachment"), "{why}: {said}");
        }
    }
}

/// Replies switched off: PUNI reads the mails, and mails nothing of its own accord,
/// neither an answer nor what a job or another chat begins there. A report goes out
/// only where the chat is surely the owner's, and what was ordered with the
/// `message` tool to everybody, also to somebody who has written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_replies_only_what_was_ordered_is_mailed() {
    use punibot_core::agent::{deliver_background, InputOrigin, TurnInput};
    use punibot_core::channels::{stored_target, OutKind, Outbound, Target};
    let _turn = PAIRING.lock().await;
    let mut w = World::new().await;
    w.set("autoReplyEnabled", json!(false));
    w.on().await;
    w.off().await;
    // (One without a subject and an id is answered as little as any other.)
    let key = "email:alice@example.com";
    let answers = || w.state.db.lock().unwrap().get_messages(key).unwrap().iter().filter(|m| m.role == "assistant").count();
    w.put(20, mail("Alice <Alice@Example.com>", "", "", "Please pay"));
    w.on().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while answers() == 0 || punibot_core::sessions::is_running(&w.state, key).await {
        assert!(std::time::Instant::now() < deadline, "the mail was not read");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (n, origin) in [InputOrigin::Session, InputOrigin::Cron].into_iter().enumerate() {
        let word = TurnInput::background(origin, "What does she need?".into(), "What does she need?".into());
        assert_eq!(deliver_background(&w.state, key, word).await.unwrap().outcome, "completed");
        assert_eq!(answers(), n + 2);
    }
    w.wait_sent(0).await;
    // Where somebody else is let in as well, nobody can say that the chat is the
    // owner's. (Another test has let one in for good.)
    for (channel, id) in punibot_core::pairing::approved_list() {
        punibot_core::pairing::revoke(&channel, &id);
    }
    for (people, mails) in [(json!(["alice@example.com", "lan@example.com"]), 0), (json!(["alice@example.com"]), 1)] {
        w.state.config.write().await.channels.get_mut("email").unwrap()["allowFrom"] = people;
        punibot_core::automation::post_assistant_message(&w.state, key, "a report", "heartbeat").await;
        w.wait_sent(mails).await;
    }

    let (email, _) = w.state.channels.get("email").await.unwrap();
    let lan = Target::new("lan@example.com");
    for (n, to) in [stored_target(&w.state, key).unwrap(), lan].into_iter().enumerate() {
        let own = Outbound { proactive: true, ..Outbound::text(to, "As ordered", OutKind::Answer) };
        assert!(email.send(&own).await.unwrap_err().message.contains("Auto reply enabled"));
        email.send(&Outbound { ordered: true, ..own }).await.unwrap();
        w.wait_sent(n + 2).await;
    }
    let hers = w.sent_to("alice@example.com");
    assert!(hers.len() == 2 && hers[0].contains("a report") && hers[1].contains("As ordered") && w.sent_to("lan@example.com").len() == 1, "{hers:?}");
    w.off().await;
}

/// The mail goes out once, and whoever sent it hears which file is not in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_cannot_go_is_told() {
    let _turn = PAIRING.lock().await;
    let w = World::new().await;
    w.on().await;
    let dir = std::env::temp_dir().join(format!("punibot-email-files-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [dir.join("big.zip"), dir.join("small.txt")];
    std::fs::File::create(&files[0]).unwrap().set_len(3_000_000).unwrap();
    std::fs::write(&files[1], "x").unwrap();
    let send = async |text: &str, files: &[PathBuf]| punibot_core::channels::send_outbound(&w.state, "email", "lan@example.com", text, files, &[]).await.unwrap_err();
    let e = send("Here is the report", &files).await;
    assert_eq!(e, "The message went out, but without big.zip (it has 3.0 MB, and the setting maxAttachmentSize of the email channel allows 2.0 MB)");
    let e = send("", &files[..1]).await;
    assert!(e.starts_with("Nothing was sent: big.zip ("), "{e}");
    let sent = w.sent_to("lan@example.com");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("Here is the report") && sent[0].contains("[attachment: big.zip - too large]") && sent[0].contains("filename=\"small.txt\""), "{}", sent[0]);
    w.off().await;
    let _ = std::fs::remove_dir_all(dir);
}
