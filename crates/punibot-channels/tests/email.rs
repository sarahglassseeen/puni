//! The email channel against fake IMAP and SMTP servers on 127.0.0.1 and a
//! fake OpenAI server: an allowed sender's mail is answered by SMTP (threaded,
//! `Re:` subject) and marked seen; an unknown sender gets the pairing code.

use punibot_core::channels::{register_driver, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

type Log = Arc<Mutex<Vec<String>>>;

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
                        let n = mailbox.lock().unwrap().mails.len();
                        format!("* {n} EXISTS\r\n* OK [UIDVALIDITY 7] UIDs valid\r\n{tag} OK [READ-WRITE] done\r\n").into_bytes()
                    } else if up == "UID SEARCH UNSEEN" {
                        let uids: Vec<String> = mailbox.lock().unwrap().mails.iter().filter(|(_, m)| !m.1).map(|(u, _)| u.to_string()).collect();
                        format!("* SEARCH {}\r\n{tag} OK done\r\n", uids.join(" ")).into_bytes()
                    } else if let Some(rest) = up.strip_prefix("UID FETCH ") {
                        let (uid, item) = rest.split_once(' ').unwrap_or((rest, ""));
                        let raw = mailbox.lock().unwrap().mails.get(&uid.parse().unwrap_or(0)).map(|m| m.0.clone());
                        match raw {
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

fn mail(from: &str, subject: &str, id: &str, body: &str) -> Vec<u8> {
    format!("From: {from}\r\nTo: bot@example.com\r\nSubject: {subject}\r\nMessage-ID: {id}\r\nDate: Thu, 03 Dec 2026 10:00:00 +0000\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n").into_bytes()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_allowed_mail_and_pairs_unknown_senders() {
    let root = std::env::temp_dir().join(format!("punibot-email-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::env::set_var("PUNIBOT_HOME", &root);

    let mailbox = Arc::new(Mutex::new(Mailbox { mails: BTreeMap::new() }));
    {
        let mut mb = mailbox.lock().unwrap();
        mb.mails.insert(1, (mail("Alice <Alice@Example.com>", "Invoice", "<m1@example.com>", "Please pay"), false));
        mb.mails.insert(2, (mail("bob@other.example", "=?utf-8?q?Xin_ch=C3=A0o?=", "<m2@other.example>", "Who are you?"), false));
        mb.mails.insert(3, (mail("bot@example.com", "Loop", "<m3@example.com>", "my own mail"), false));
    }
    let imap_log: Log = Default::default();
    let smtp_log: Log = Default::default();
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
    cfg.channels.insert("email".into(), section.clone());
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);

    // Settings → Check.
    let factory = punibot_channels::email::Factory;
    let sec = section.as_object().unwrap().clone();
    let ctx = ChannelContext::new(state.clone(), "email", sec.clone(), &cfg);
    assert_eq!(factory.verify(&ctx).await, Ok("imap ok, smtp ok as bot@example.com".to_string()));
    let mut bad = sec.clone();
    bad.insert("imapPassword".into(), json!("wrong"));
    let err = factory.verify(&ChannelContext::new(state.clone(), "email", bad, &cfg)).await.unwrap_err();
    assert!(err.contains("rejected the username or password"), "{err}");
    let mut no_consent = sec.clone();
    no_consent.insert("consentGranted".into(), json!(false));
    assert!(factory.create(ChannelContext::new(state.clone(), "email", no_consent, &cfg)).err().unwrap().contains("consent"));

    register_driver(Arc::new(punibot_channels::email::Factory));
    state.channels.sync_channel(&state, &cfg, "email").await;

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while sent.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let status = state.channels.status("email").await;
    assert_eq!(status.state, ChannelState::Running, "{status:?}");
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "{sent:?}\nSMTP: {:?}\nIMAP: {:?}", smtp_log.lock().unwrap(), imap_log.lock().unwrap());

    let (_, reply) = sent.iter().find(|(to, _)| to == "alice@example.com").expect("reply to alice");
    assert!(reply.contains("Subject: Re: Invoice\r\n"), "{reply}");
    assert!(reply.contains("In-Reply-To: <m1@example.com>\r\n"), "{reply}");
    assert!(reply.contains("References: <m1@example.com>\r\n"), "{reply}");
    assert!(reply.contains("To: alice@example.com\r\n"), "{reply}");
    assert!(reply.contains("From: \"Punibot\" <bot@example.com>\r\n"), "{reply}");
    assert!(reply.contains("Hello from the bot"), "{reply}");

    let (_, pairing) = sent.iter().find(|(to, _)| to == "bob@other.example").expect("pairing mail to bob");
    assert!(pairing.contains("pairing code"), "{pairing}");
    assert!(pairing.contains("Auto-Submitted: auto-replied"), "{pairing}");
    assert!(pairing.contains("In-Reply-To: <m2@other.example>"), "{pairing}");
    let pending: Value = punibot_core::pairing::list_payload();
    assert!(pending.to_string().contains("bob@other.example"), "{pending}");

    let imap = imap_log.lock().unwrap().clone();
    let has = |s: &str| imap.iter().any(|l| l.contains(s));
    assert!(has("UID STORE 1 +FLAGS (\\Seen)"), "{imap:?}");
    assert!(has("UID STORE 2 +FLAGS (\\Seen)"), "{imap:?}");
    assert!(has("UID STORE 3 +FLAGS (\\Seen)"), "own mail is marked seen: {imap:?}");
    // Bodies are fetched only for the allowed sender.
    assert!(has("UID FETCH 1 (BODY.PEEK[])"), "{imap:?}");
    assert!(!has("UID FETCH 2 (BODY.PEEK[])") && !has("UID FETCH 3 (BODY.PEEK[])"), "{imap:?}");
    assert!(mailbox.lock().unwrap().mails.values().all(|m| m.1));

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
