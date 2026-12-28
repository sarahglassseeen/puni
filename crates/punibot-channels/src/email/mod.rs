//! Email channel: polls an IMAP mailbox for unseen mail and answers by SMTP
//! (ported from nanobot's `channels/email`).
//!
//! - Inbound: every `pollIntervalSeconds`, a search for unseen mail that came
//!   after the channel was switched on (`state.rs`); for each message the
//!   headers are fetched first and checked (own address, auto replies, SPF/DKIM
//!   from a trusted `Authentication-Results` header, `allowFrom`); only accepted
//!   mail is fetched whole. Delivered mail is marked `\Seen` and then deleted or
//!   moved when `postAction` says so.
//! - The mail of strangers stays unread for the owner, whose normal mailbox
//!   this often is. A stranger gets the pairing code by mail (core sends it),
//!   but no second mail while that code is good, a few strangers an hour at
//!   most, and never in answer to a list, a newsletter or an automatic mail.
//! - Outbound: one plain-text mail per answer (progress and tool hints are
//!   not mailed), threaded with `In-Reply-To`/`References`, attachments as
//!   multipart/mixed. `autoReplyEnabled: false` makes the channel receive
//!   only: replies to people who wrote in are refused.
//!
//! The reply target is the sender's address; its `meta` holds the last
//! mail's `message_id`, `references` and `subject`.

pub mod auth;
pub mod imap;
pub mod mime;
mod net;
pub mod smtp;
mod state;

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop};
use regex::Regex;
use serde_json::{json, Value};

use crate::util;

pub struct Factory;

#[derive(Debug, Clone, Copy, PartialEq)]
enum PostAction {
    Delete,
    Move,
}

#[derive(Debug, Clone)]
pub struct Settings {
    imap_host: String,
    imap_port: u16,
    imap_user: String,
    imap_pass: String,
    mailbox: String,
    imap_ssl: bool,
    smtp_host: String,
    smtp_port: u16,
    smtp_user: String,
    smtp_pass: String,
    smtp_ssl: bool,
    smtp_tls: bool,
    from: String,
    auto_reply: bool,
    poll: Duration,
    mark_seen: bool,
    post_action: Option<PostAction>,
    move_mailbox: String,
    expunge: bool,
    ignore_skipped: bool,
    max_body: usize,
    subject_prefix: String,
    verify_dkim: bool,
    verify_spf: bool,
    trusted: Vec<String>,
    allowed_types: Vec<String>,
    max_attachment_size: u64,
    max_attachments: usize,
    self_addresses: HashSet<String>,
}

fn port(ctx: &ChannelContext, key: &str, default: i64) -> Result<u16, String> {
    let p = ctx.int(key, default);
    u16::try_from(p).ok().filter(|p| *p > 0).ok_or_else(|| format!("{key} must be between 1 and 65535"))
}

fn normalize_address(value: &str) -> String {
    let (_, addr) = mime::parse_addr(value);
    if addr.contains('@') { addr } else { String::new() }
}

impl Settings {
    pub fn load(ctx: &ChannelContext) -> Result<Settings, String> {
        if !ctx.bool("consentGranted", false) {
            return Err("Email is disabled until you grant consent: set consentGranted to true once the mailbox owner allows punibot to read and answer this mailbox.".into());
        }
        let mut trusted = Vec::new();
        for id in ctx.list("trustedAuthservIds") {
            let n = auth::normalize_authserv_id(&id).ok_or_else(|| format!("invalid trustedAuthservIds entry '{id}': use exact authserv-id values, not wildcards or URLs"))?;
            if !trusted.contains(&n) {
                trusted.push(n);
            }
        }
        let post_action = match ctx.str("postAction").to_ascii_lowercase().as_str() {
            "" | "none" | "null" => None,
            "delete" => Some(PostAction::Delete),
            "move" => Some(PostAction::Move),
            other => return Err(format!("postAction must be 'delete' or 'move', not '{other}'")),
        };
        let s = Settings {
            imap_host: ctx.str("imapHost"),
            imap_port: port(ctx, "imapPort", 993)?,
            imap_user: ctx.str("imapUsername"),
            imap_pass: ctx.str("imapPassword"),
            mailbox: ctx.str_or("imapMailbox", "INBOX"),
            imap_ssl: ctx.bool("imapUseSsl", true),
            smtp_host: ctx.str("smtpHost"),
            smtp_port: port(ctx, "smtpPort", 587)?,
            smtp_user: ctx.str("smtpUsername"),
            smtp_pass: ctx.str("smtpPassword"),
            smtp_ssl: ctx.bool("smtpUseSsl", false),
            smtp_tls: ctx.bool("smtpUseTls", true),
            from: ctx.str("fromAddress"),
            auto_reply: ctx.bool("autoReplyEnabled", true),
            poll: Duration::from_secs(ctx.int("pollIntervalSeconds", 30).max(5) as u64),
            mark_seen: ctx.bool("markSeen", true),
            post_action,
            move_mailbox: ctx.str("postActionMoveMailbox"),
            expunge: ctx.bool("postActionExpunge", false),
            ignore_skipped: ctx.bool("postActionIgnoreSkipped", true),
            max_body: ctx.int("maxBodyChars", 12000).max(0) as usize,
            // Not `ctx.str`: the trailing space of "Re: " matters.
            subject_prefix: ctx.value("subjectPrefix").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("Re: ").to_string(),
            verify_dkim: ctx.bool("verifyDkim", true),
            verify_spf: ctx.bool("verifySpf", true),
            trusted,
            allowed_types: ctx.list("allowedAttachmentTypes").into_iter().map(|t| t.to_ascii_lowercase()).collect(),
            max_attachment_size: ctx.int("maxAttachmentSize", 2_000_000).max(0) as u64,
            max_attachments: ctx.int("maxAttachmentsPerEmail", 5).max(0) as usize,
            self_addresses: HashSet::new(),
        };
        let mut missing = Vec::new();
        for (key, v) in [
            ("imapHost", &s.imap_host),
            ("imapUsername", &s.imap_user),
            ("imapPassword", &s.imap_pass),
            ("smtpHost", &s.smtp_host),
            ("smtpUsername", &s.smtp_user),
            ("smtpPassword", &s.smtp_pass),
        ] {
            if v.is_empty() {
                missing.push(key);
            }
        }
        if (s.verify_spf || s.verify_dkim) && s.trusted.is_empty() {
            missing.push("trustedAuthservIds (or turn off verifySpf and verifyDkim)");
        }
        if s.post_action == Some(PostAction::Move) && s.move_mailbox.is_empty() {
            missing.push("postActionMoveMailbox");
        }
        if !missing.is_empty() {
            return Err(format!("Email is not configured, missing: {}", missing.join(", ")));
        }
        let self_addresses = [&s.from, &s.smtp_user, &s.imap_user].iter().map(|a| normalize_address(a)).filter(|a| !a.is_empty()).collect();
        Ok(Settings { self_addresses, ..s })
    }

    /// The `From` of our mail.
    fn sender_header(&self) -> &str {
        [&self.from, &self.smtp_user, &self.imap_user].into_iter().find(|s| !s.is_empty()).map(String::as_str).unwrap_or("")
    }

    fn reply_subject(&self, base: &str) -> String {
        let s = base.trim();
        let s = if s.is_empty() { "punibot reply" } else { s };
        if s.to_lowercase().starts_with("re:") { s.to_string() } else { format!("{}{s}", self.subject_prefix) }
    }
}

/// Machine-sent mail that must not get an answer (RFC 3834 and common
/// vendor headers, bounces).
pub fn is_auto_generated(msg: &mime::Part) -> bool {
    let low = |n: &str| msg.header(n).map(|v| v.trim().to_ascii_lowercase());
    if low("Auto-Submitted").is_some_and(|v| !v.is_empty() && v.split(';').next().unwrap_or("").trim() != "no") {
        return true;
    }
    if low("Precedence").is_some_and(|v| matches!(v.as_str(), "bulk" | "junk" | "list" | "auto_reply")) {
        return true;
    }
    if msg.header("X-Autoreply").is_some() || msg.header("X-Autorespond").is_some() {
        return true;
    }
    low("Return-Path").is_some_and(|v| v == "<>")
}

/// Whether nobody waits for an answer to this mail: automatic mail, lists and
/// newsletters (`List-Id`, `List-Unsubscribe` …), senders whose address says
/// that it is not read. Only strangers are judged by it; what somebody in
/// `allowFrom` sends through a list is his mail all the same.
fn expects_no_answer(msg: &mime::Part, sender: &str) -> bool {
    static NOT_READ: OnceLock<Regex> = OnceLock::new();
    let not_read = NOT_READ.get_or_init(|| {
        Regex::new(r"(?:^|[^a-z])(?:no|dont|do[._-]?not)[._-]?repl(?:y|ies)|^(?:mailer-daemon|postmaster|bounces?)\b").expect("valid regex")
    });
    let list = |name: &str| name.get(..5).is_some_and(|start| start.eq_ignore_ascii_case("list-"));
    is_auto_generated(msg) || msg.headers.iter().any(|(name, _)| list(name)) || not_read.is_match(sender)
}

/// Shell-style `*`/`?` match (fnmatch), case-insensitive.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.to_lowercase().chars().collect(), text.to_lowercase().chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

fn cap_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// Message-IDs of `References` + `Message-ID` (at most the last 20).
fn reference_chain(references: &str, message_id: &str) -> Vec<String> {
    let mut ids: Vec<String> = references.split_whitespace().filter(|s| s.starts_with('<') && s.ends_with('>')).map(str::to_string).collect();
    if !message_id.is_empty() && !ids.iter().any(|i| i == message_id) {
        ids.push(message_id.to_string());
    }
    let skip = ids.len().saturating_sub(20);
    ids.split_off(skip)
}

/// The text for the agent, as nanobot words it.
fn agent_text(sender: &str, subject: &str, date: &str, body: &str, max_body: usize, saved: &[PathBuf]) -> String {
    let body = if body.is_empty() { "(empty email body)" } else { body };
    let mut text = format!("[EMAIL-CONTEXT] Email received.\nFrom: {sender}\nSubject: {subject}\nDate: {date}\n\n{}", cap_chars(body, max_body));
    for p in saved {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        text.push_str(&format!("\n[attachment: {name} — saved to {}]", p.display()));
    }
    text
}

struct Email {
    ctx: ChannelContext,
    s: Settings,
    /// The mail server took a pairing text (core sends it, and tells nobody).
    pairing_sent: AtomicBool,
}

/// What the poller remembers between polls.
#[derive(Default)]
struct PollState {
    /// Which mail was handled already (delivered or skipped), also before a
    /// restart, and who got the pairing text.
    book: state::Book,
    /// Mail of allowed people that failed the check of its sender. Perhaps only
    /// the settings are wrong: the next start looks at it again, this run does not.
    refused: HashSet<u32>,
    /// Delivered, but marking `\Seen` failed: retried every poll.
    pending_seen: BTreeSet<String>,
    /// Waiting for their post-action (after `\Seen` succeeded).
    deferred: BTreeSet<String>,
}

enum Fail {
    /// Credentials refused: stop the channel.
    Fatal(String),
    Retry(String),
}

impl From<imap::Error> for Fail {
    fn from(e: imap::Error) -> Self {
        match e {
            imap::Error::Auth(_) => Fail::Fatal(e.to_string()),
            _ => Fail::Retry(e.to_string()),
        }
    }
}

async fn imap_session(s: &Settings, read_only: bool) -> Result<(imap::Imap, imap::Opened), imap::Error> {
    let mut im = imap::Imap::connect(&s.imap_host, s.imap_port, s.imap_ssl).await?;
    im.login(&s.imap_user, &s.imap_pass).await?;
    let opened = im.select(&s.mailbox, read_only).await?;
    Ok((im, opened))
}

async fn smtp_session(s: &Settings) -> Result<smtp::Smtp, smtp::Error> {
    let mut sm = smtp::Smtp::connect(&s.smtp_host, s.smtp_port, s.smtp_ssl, s.smtp_tls).await?;
    sm.login(&s.smtp_user, &s.smtp_pass).await?;
    Ok(sm)
}

impl Email {
    async fn poll(self: &Arc<Self>, st: &mut PollState) -> Result<(), Fail> {
        let s = &self.s;
        let (mut im, opened) = imap_session(s, false).await?;
        self.ctx.set_connected(Some(s.imap_user.clone()));
        let result = self.poll_session(&mut im, opened, st).await;
        st.book.save();
        im.logout().await;
        result
    }

    async fn poll_session(self: &Arc<Self>, im: &mut imap::Imap, opened: imap::Opened, st: &mut PollState) -> Result<(), Fail> {
        let s = &self.s;
        let Some(validity) = opened.uidvalidity.filter(|v| *v != 0) else {
            return Err(Fail::Retry("IMAP UIDVALIDITY missing or invalid; refusing UID operations".into()));
        };
        let next = match opened.uidnext {
            Some(n) => Some(n),
            None => im.uidnext(&s.mailbox).await?,
        };
        let Some(next) = next.filter(|n| *n != 0) else {
            // Without it old mail cannot be told from new.
            return Err(Fail::Retry("IMAP UIDNEXT missing or invalid; refusing to read the mailbox".into()));
        };
        if st.book.open(validity, next) {
            // A mailbox never seen before, or a new UID epoch: old UIDs mean nothing now.
            st.refused.clear();
            st.pending_seen.clear();
            st.deferred.clear();
            st.book.save();
        }

        // Retry acknowledgements that failed last time.
        for uid in st.pending_seen.clone() {
            if im.uid_store_flag(&uid, "\\Seen").await? {
                st.pending_seen.remove(&uid);
            }
        }

        let mut found = im.uid_search(&format!("UID {}:* UNSEEN", st.book.mark())).await;
        if matches!(found, Err(imap::Error::Server(_))) {
            // Some servers refuse a range that no mail lies in.
            found = im.uid_search("UNSEEN").await;
        }
        // (`*` stands for the newest mail, also when that lies below the mark.)
        let unread: BTreeSet<u32> = found?.iter().filter_map(|u| u.parse().ok()).collect();
        let mut new = st.book.new_among(&unread);
        new.retain(|n| !st.refused.contains(n));

        let mut delivered = Vec::new();
        let mut skipped = Vec::new();
        for n in new {
            let uid = n.to_string();
            let Some(head) = im.uid_fetch(&uid, "BODY.PEEK[HEADER]").await? else {
                st.book.look_again(n);
                continue;
            };
            let headers = mime::parse(&head);
            let from_raw = headers.header("From").unwrap_or("");
            let (sender_name, sender) = mime::parse_addr(from_raw);
            if sender.is_empty() || !sender.contains('@') {
                st.book.settle(n);
                continue;
            }
            let allowed = self.ctx.is_allowed(&sender);
            if s.self_addresses.contains(&sender) || allowed && is_auto_generated(&headers) {
                eprintln!("email: ignoring mail from {sender} (own address or automatic reply)");
                st.book.settle(n);
                if s.mark_seen {
                    im.uid_store_flag(&uid, "\\Seen").await?;
                }
                skipped.push(uid);
                continue;
            }
            // A stranger's mail is the owner's to read: it is never marked.
            let now = chrono::Utc::now().timestamp();
            if !allowed && (expects_no_answer(&headers, &sender) || !st.book.may_write_to(&sender, now)) {
                st.book.settle(n);
                skipped.push(uid);
                continue;
            }
            if s.verify_spf || s.verify_dkim {
                let (spf, dkim) = auth::check(&headers.headers_all("From"), &headers.headers_all("Authentication-Results"), &sender, &s.trusted);
                if (s.verify_spf && !spf) || (s.verify_dkim && !dkim) {
                    let which = if s.verify_spf && !spf { "SPF" } else { "DKIM" };
                    eprintln!("email: mail from {sender} rejected: {which} verification failed (no aligned pass from a trusted Authentication-Results header)");
                    if allowed {
                        st.book.look_again(n);
                        st.refused.insert(n);
                    } else {
                        st.book.settle(n);
                    }
                    skipped.push(uid);
                    continue;
                }
            }
            let message_id = headers.header("Message-ID").unwrap_or("").trim().to_string();
            let subject = headers.header_text("Subject");
            let meta = json!({
                "message_id": message_id,
                "references": reference_chain(headers.header("References").unwrap_or(""), "").join(" "),
                "subject": subject,
            });
            let inbound = |text: String, media: Vec<PathBuf>, meta: Value| Inbound {
                sender_id: sender.clone(),
                sender_name: Some(sender_name.clone()).filter(|n| !n.is_empty()),
                chat_id: sender.clone(),
                text,
                media,
                is_dm: true,
                meta,
                ..Default::default()
            };
            if !allowed {
                // Core mails the pairing code; the body is never downloaded.
                let me: Arc<dyn Channel> = self.clone();
                self.pairing_sent.store(false, Ordering::SeqCst);
                self.ctx.receive(me, inbound(String::new(), Vec::new(), meta)).await;
                st.book.wrote_to(&sender, now, self.pairing_sent.load(Ordering::SeqCst));
                st.book.settle(n);
                st.book.save();
                skipped.push(uid);
                continue;
            }

            let raw = match im.uid_fetch(&uid, "BODY.PEEK[]").await? {
                Some(raw) => raw,
                None => match im.uid_fetch(&uid, "RFC822").await? {
                    Some(raw) => raw,
                    None => {
                        st.book.look_again(n);
                        continue;
                    }
                },
            };
            let msg = mime::parse(&raw);
            let date = msg.header("Date").unwrap_or("").trim().to_string();
            let body = mime::extract_text(&msg);
            let saved = if s.allowed_types.is_empty() { Vec::new() } else { self.save_attachments(&msg, &uid) };
            let mut meta = meta;
            meta["uid"] = json!(uid);
            meta["date"] = json!(date);
            let text = agent_text(&sender, &subject, &date, &body, s.max_body, &saved);
            let me: Arc<dyn Channel> = self.clone();
            if !self.ctx.receive(me, inbound(text, saved, meta)).await {
                st.book.look_again(n);
                continue;
            }
            // At once: what is being answered must not be answered again after a restart.
            st.book.settle(n);
            st.book.save();
            delivered.push(uid);
        }
        st.book.read_up_to(next);

        if s.mark_seen {
            for uid in &delivered {
                if !im.uid_store_flag(uid, "\\Seen").await.unwrap_or(false) {
                    st.pending_seen.insert(uid.clone());
                }
            }
        }
        if s.post_action.is_some() {
            st.deferred.extend(delivered);
            if !s.ignore_skipped {
                st.deferred.extend(skipped);
            }
            // Never remove a message whose \Seen is still pending.
            let ready: Vec<String> = st.deferred.iter().filter(|u| !st.pending_seen.contains(*u)).cloned().collect();
            for uid in ready {
                // Not retried: MOVE/COPY may have worked even when the reply was lost.
                st.deferred.remove(&uid);
                self.post_action(im, &uid).await?;
            }
        }
        Ok(())
    }

    async fn post_action(&self, im: &mut imap::Imap, uid: &str) -> Result<(), imap::Error> {
        let s = &self.s;
        if s.post_action == Some(PostAction::Move) {
            if im.has("MOVE") {
                if !im.uid_copy_or_move("MOVE", uid, &s.move_mailbox).await? {
                    eprintln!("email: moving UID {uid} to {} failed", s.move_mailbox);
                }
                return Ok(());
            }
            if !im.uid_copy_or_move("COPY", uid, &s.move_mailbox).await? {
                eprintln!("email: copying UID {uid} to {} failed", s.move_mailbox);
                return Ok(());
            }
        }
        if !im.uid_store_flag(uid, "\\Deleted").await? {
            eprintln!("email: could not flag UID {uid} deleted");
            return Ok(());
        }
        // UID EXPUNGE touches only this message; plain EXPUNGE all \Deleted ones.
        if im.has("UIDPLUS") && im.uid_expunge(uid).await? {
            return Ok(());
        }
        if s.expunge {
            im.expunge().await?;
        }
        Ok(())
    }

    fn save_attachments(&self, msg: &mime::Part, uid: &str) -> Vec<PathBuf> {
        let s = &self.s;
        let dir = self.ctx.media_dir();
        let mut saved = Vec::new();
        for part in mime::attachments(msg) {
            if saved.len() >= s.max_attachments {
                break;
            }
            let ctype = part.content_type().0;
            if !s.allowed_types.iter().any(|p| glob_match(p, &ctype)) {
                continue;
            }
            let data = part.decoded();
            if data.len() as u64 > s.max_attachment_size {
                eprintln!("email: attachment skipped: {} bytes is over maxAttachmentSize", data.len());
                continue;
            }
            let name = part.filename().unwrap_or_else(|| "attachment".into());
            match util::save_bytes(&dir, &format!("{uid}_{name}"), &data) {
                Ok(p) => saved.push(p),
                Err(e) => eprintln!("email: {e}"),
            }
        }
        saved
    }

    fn attachment(&self, path: &Path, used: usize) -> Result<mime::Attachment, String> {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "attachment".into());
        if used >= self.s.max_attachments {
            return Err(format!("[attachment: {name} - too many attachments]"));
        }
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file()).ok_or_else(|| format!("[attachment: {name} - send failed]"))?;
        if self.s.max_attachment_size == 0 || meta.len() > self.s.max_attachment_size {
            return Err(format!("[attachment: {name} - too large]"));
        }
        let data = std::fs::read(path).map_err(|_| format!("[attachment: {name} - send failed]"))?;
        Ok(mime::Attachment { name, mime: util::mime_for(path).to_string(), data })
    }
}

#[async_trait]
impl Channel for Email {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let s = &self.s;
        if !s.verify_spf && !s.verify_dkim {
            eprintln!("email: DKIM and SPF verification are both off; mail with a forged From is accepted");
        }
        let mailbox = format!("{}@{}/{}", s.imap_user.to_lowercase(), s.imap_host.to_lowercase(), s.mailbox);
        let mut st = PollState { book: state::Book::load(state::path(), &mailbox), ..Default::default() };
        let mut failures = 0;
        loop {
            let result = tokio::select! {
                r = self.poll(&mut st) => r,
                _ = stop.wait() => return Ok(()),
            };
            let wait = match result {
                Ok(()) => {
                    failures = 0;
                    s.poll
                }
                Err(Fail::Fatal(e)) => return Err(e),
                Err(Fail::Retry(e)) => {
                    eprintln!("email: {e}");
                    self.ctx.set_reconnecting(&e);
                    failures += 1;
                    util::backoff(failures).max(Duration::from_secs(5)).min(s.poll.max(Duration::from_secs(60)))
                }
            };
            if !stop.sleep(wait).await {
                return Ok(());
            }
        }
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        if matches!(msg.kind, OutKind::Progress | OutKind::ToolHint) {
            return Ok(());
        }
        let s = &self.s;
        let to = normalize_address(&msg.target.chat_id);
        if to.is_empty() {
            return Err(SendError::fatal(format!("'{}' is not an email address", msg.target.chat_id)));
        }
        let t = &msg.target;
        let in_reply_to = t.meta_str("message_id").map(str::to_string);
        let is_reply = in_reply_to.is_some() || t.meta_str("subject").is_some();
        if is_reply && !s.auto_reply && !msg.proactive {
            return Err(SendError::fatal("Email autoReplyEnabled is false: replies are not sent"));
        }

        let mut attachments = Vec::new();
        let mut notes = Vec::new();
        for p in &msg.media {
            match self.attachment(p, attachments.len()) {
                Ok(a) => attachments.push(a),
                Err(note) => notes.push(note),
            }
        }
        let mut body = msg.text.trim_end().to_string();
        for row in &msg.buttons {
            body.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        if !notes.is_empty() {
            body = if body.trim().is_empty() { notes.join("\n") } else { format!("{body}\n\n{}", notes.join("\n")) };
        }

        let from = s.sender_header().to_string();
        let domain = normalize_address(&from).rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or_else(|| "punibot.local".into());
        let mail = mime::OutMail {
            from: from.clone(),
            to: to.clone(),
            subject: s.reply_subject(t.meta_str("subject").unwrap_or("")),
            body,
            references: in_reply_to.as_deref().map(|id| reference_chain(t.meta_str("references").unwrap_or(""), id)).unwrap_or_default(),
            in_reply_to,
            attachments,
            auto_reply: msg.kind == OutKind::Pairing,
            message_id: format!("<{}@{domain}>", uuid::Uuid::new_v4().simple()),
        };
        let data = mime::build(&mail);
        let envelope_from = normalize_address(&from);
        let result = async {
            let mut sm = smtp_session(s).await?;
            sm.send(&envelope_from, std::slice::from_ref(&to), &data).await?;
            sm.quit().await;
            Ok::<(), smtp::Error>(())
        }
        .await;
        if result.is_ok() && msg.kind == OutKind::Pairing {
            self.pairing_sent.store(true, Ordering::SeqCst);
        }
        result.map_err(|e| match e {
            smtp::Error::Temp(m) => SendError::retry(format!("email to {to}: {m}")),
            e => SendError::fatal(format!("email to {to}: {e}")),
        })
    }
}

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "email"
    }

    fn create(&self, mut ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let s = Settings::load(&ctx)?;
        // Addresses are compared in lower case (the sender id is lowered).
        match ctx.section.get_mut("allowFrom") {
            Some(Value::Array(list)) => list.iter_mut().for_each(|v| {
                if let Value::String(a) = v {
                    *a = a.trim().to_lowercase();
                }
            }),
            Some(Value::String(a)) => *a = a.to_lowercase(),
            _ => {}
        }
        Ok(Arc::new(Email { ctx, s, pairing_sent: AtomicBool::new(false) }))
    }

    /// What comes into the mailbox now is the owner's alone, also once the
    /// channel is on again.
    fn switched_off(&self) {
        state::Book::load(state::path(), "").save();
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let s = Settings::load(ctx)?;
        match imap_session(&s, true).await {
            Ok((im, _)) => im.logout().await,
            Err(imap::Error::Auth(_)) => return Err("IMAP rejected the username or password.".into()),
            Err(imap::Error::Server(e)) if e.starts_with("mailbox") => return Err(format!("IMAP connected, but the selected {e}")),
            Err(e) => return Err(format!("IMAP: {e}")),
        }
        match smtp_session(&s).await {
            Ok(sm) => sm.quit().await,
            Err(smtp::Error::Auth(_)) => return Err("imap ok, but SMTP rejected the username or password.".into()),
            Err(e) => return Err(format!("imap ok, but SMTP: {e}")),
        }
        Ok(format!("imap ok, smtp ok as {}", normalize_address(s.sender_header())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert!(glob_match("image/*", "image/png"));
        assert!(glob_match("*", "application/pdf"));
        assert!(glob_match("application/pdf", "Application/PDF"));
        assert!(!glob_match("image/*", "application/pdf"));
        assert!(glob_match("text/?lain", "text/plain"));
        assert_eq!(cap_chars("héllo", 2), "hé");
        assert_eq!(reference_chain("<a@x> junk <b@x>", "<c@x>"), ["<a@x>", "<b@x>", "<c@x>"]);
        assert_eq!(reference_chain("<a@x>", "<a@x>"), ["<a@x>"]);
        let t = agent_text("a@x", "Hi", "today", "", 100, &[]);
        assert!(t.starts_with("[EMAIL-CONTEXT] Email received.\nFrom: a@x\nSubject: Hi\nDate: today\n\n(empty email"));
    }

    #[test]
    fn auto_replies_are_detected() {
        let p = |h: &str| mime::parse(format!("{h}\r\nFrom: a@b.c\r\n\r\nx").as_bytes());
        assert!(is_auto_generated(&p("Auto-Submitted: auto-replied")));
        assert!(!is_auto_generated(&p("Auto-Submitted: no")));
        assert!(is_auto_generated(&p("Precedence: bulk")));
        assert!(is_auto_generated(&p("Return-Path: <>")));
        assert!(is_auto_generated(&p("X-Autoreply: yes")));
        assert!(!is_auto_generated(&p("Precedence: first-class")));
    }

    #[test]
    fn mail_nobody_waits_for_an_answer_to() {
        let none = |header: &str, sender: &str| expects_no_answer(&mime::parse(format!("{header}\r\nFrom: {sender}\r\n\r\nx").as_bytes()), sender);
        for header in ["List-Unsubscribe: <https://x.example/u>", "list-id: News <news.x.example>", "Auto-Submitted: auto-generated", "Precedence: bulk", "Return-Path: <>"] {
            assert!(none(header, "shop@x.example"), "{header}");
        }
        for sender in ["noreply@x.example", "no-reply-accounts@x.example", "orders.no_reply@x.example", "do-not-reply@x.example", "donotreply@x.example", "bot@noreply.x.example", "mailer-daemon@x.example", "bounces+17@x.example"] {
            assert!(none("Subject: hi", sender), "{sender}");
        }
        // People, also those with a name like that.
        for sender in ["lan@x.example", "bruno@reply.example", "casino-reply@x.example", "bouncer@x.example", "reply@x.example"] {
            assert!(!none("Subject: Re: no-reply", sender), "{sender}");
        }
        assert!(!none("Listen: up", "lan@x.example"));
    }
}
