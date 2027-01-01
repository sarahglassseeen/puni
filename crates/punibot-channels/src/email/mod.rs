//! Email channel: polls an IMAP mailbox for unseen mail and answers by SMTP
//! (ported from nanobot's `channels/email`).
//!
//! - Inbound: every `pollIntervalSeconds`, a search for unseen mail that came
//!   after the channel was switched on (`state.rs`); for each message the
//!   headers are fetched first and checked (own address, auto replies, SPF/DKIM
//!   from a trusted `Authentication-Results` header, `allowFrom`); only accepted
//!   mail is fetched whole. Delivered mail is marked `\Seen` and then deleted or
//!   moved when `postAction` says so.
//! - A mail that is too large, or whose download has failed twice, is read only
//!   as far as its beginning, so that it does not hold up those behind it; what
//!   is not kept of a mail (`allowedAttachmentTypes`, `maxAttachmentSize`) is
//!   named to the model, with the reason.
//! - The mail of strangers stays unread for the owner, whose normal mailbox
//!   this often is. A stranger gets the pairing code by mail (core sends it),
//!   but no second mail while that code is good, a few strangers an hour at
//!   most, and never in answer to a list, a newsletter or an automatic mail.
//! - Outbound: one plain-text mail per answer (progress and tool hints are
//!   not mailed), threaded with `In-Reply-To`/`References`, attachments as
//!   multipart/mixed. `autoReplyEnabled: false` makes the channel receive
//!   only: nothing is mailed but what was ordered with the `message` tool, and
//!   reports to the owner himself.
//!
//! The reply target is the sender's address; its `meta` holds the last
//! mail's `message_id`, `references` and `subject`.

pub mod auth;
pub mod imap;
pub mod mime;
mod net;
pub mod smtp;
mod state;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory, Inbound, OutKind, Outbound, SendError, Stop};
use punibot_core::{goals, say, sessions};
use regex::Regex;
use serde_json::{json, Value};

use crate::util;

/// So much of a mail that is not read whole: its words come first.
const BEGINNING: &str = "BODY.PEEK[]<0.262144>";
const BEGINNING_BYTES: usize = 262_144;
/// So often a mail is asked for whole, and then so often for its beginning.
const TRIES: u8 = 2;
/// So many files of a mail are named.
const NAMED_MAX: usize = 20;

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

/// The text for the agent, as nanobot words it. `missing`: what of the mail was
/// not read or kept, and why.
fn agent_text(sender: &str, subject: &str, date: &str, body: &str, max_body: usize, saved: &[PathBuf], missing: &[String]) -> String {
    let body = if body.is_empty() { "(empty email body)" } else { body };
    let mut text = format!("[EMAIL-CONTEXT] Email received.\nFrom: {sender}\nSubject: {subject}\nDate: {date}\n\n{}", cap_chars(body, max_body));
    for p in saved {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        text.push_str(&format!("\n[attachment: {name} — saved to {}]", p.display()));
    }
    for line in missing.iter().take(NAMED_MAX) {
        text.push_str(&format!("\n[{line}]"));
    }
    if missing.len() > NAMED_MAX {
        text.push_str(&format!("\n[and {} more]", missing.len() - NAMED_MAX));
    }
    if !missing.is_empty() {
        text.push_str("\n[What is named here came with the mail, but you do not have it. Do not say that there was no attachment: tell the sender that you could not read it, and why. Settings of the email channel are changed by the owner of PUNI only, under Settings → Channels → Email.]");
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
    /// restart, what is still to be done with it, and who got the pairing text.
    book: state::Book,
    /// Mail of allowed people that failed the check of its sender. Perhaps only
    /// the settings are wrong: the next start looks at it again, this run does not.
    refused: HashSet<u32>,
    /// The thread each sender's last mail belonged to that went to PUNI.
    threads: HashMap<String, String>,
    /// Polls that failed, since the last one that did not.
    failures: u32,
    /// The credentials were refused, and no login has worked since.
    wrong_login: bool,
}

impl PollState {
    /// A poll has failed: how long to wait before the next one, when mail is
    /// looked for `every` so often. `None`: there is no use in another.
    fn after(&mut self, fail: &Fail, every: Duration) -> Option<Duration> {
        self.failures += 1;
        match fail {
            // Once is not enough: a server in trouble says it of the right password too.
            Fail::Fatal(_) => {
                let again = std::mem::replace(&mut self.wrong_login, true);
                (!again).then_some(Duration::from_secs(60))
            }
            // (Many servers shut out whoever comes too often with a login they refuse.)
            Fail::Refused(_) => Some(Duration::from_secs((60u64 << (self.failures - 1).min(4)).min(900))),
            Fail::Retry(_) => Some(util::backoff(self.failures).max(Duration::from_secs(5)).min(every.max(Duration::from_secs(60)))),
        }
    }
}

enum Fail {
    /// Credentials refused: stop the channel when it happens again.
    Fatal(String),
    /// The login was refused, but perhaps not because of the credentials.
    Refused(String),
    Retry(String),
}

impl From<imap::Error> for Fail {
    fn from(e: imap::Error) -> Self {
        match e {
            imap::Error::Auth(_) => Fail::Fatal(e.to_string()),
            imap::Error::Refused(_) => Fail::Refused(e.to_string()),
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
        st.wrong_login = false;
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
            st.book.save();
        }

        // What the last look could not mark any more.
        mark_read(im, &mut st.book, s.mark_seen).await?;

        let mut found = im.uid_search(&format!("UID {}:* UNSEEN", st.book.mark())).await;
        if matches!(found, Err(imap::Error::Server(_))) {
            // Some servers refuse a range that no mail lies in.
            found = im.uid_search("UNSEEN").await;
        }
        // (`*` stands for the newest mail, also when that lies below the mark.)
        let uids = |found: Vec<String>| found.iter().filter_map(|u| u.parse().ok()).collect::<BTreeSet<u32>>();
        let unread = uids(found?);
        // Those that wait for their turn are answered also when the owner has read them
        // meanwhile, but not once they are gone.
        let waiting = st.book.waiting();
        if !waiting.is_empty() {
            match im.uid_search(&format!("UID {waiting} UNDELETED")).await {
                // (It does not say: then they stay.)
                Err(imap::Error::Server(_)) => {}
                there => st.book.still_there(&uids(there?)),
            }
        }
        let mut new = st.book.new_among(&unread);
        new.retain(|n| !st.refused.contains(n));
        // One whose download has failed waits until those behind it are read.
        new.sort_by_key(|n| st.book.failures(*n));

        let leave = s.post_action.is_some();
        let leave_skipped = leave && !s.ignore_skipped;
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
                st.book.owe_skipped(n, s.mark_seen, leave_skipped);
                continue;
            }
            // A stranger's mail is the owner's to read: it is never marked.
            let now = chrono::Utc::now().timestamp();
            if !allowed && (expects_no_answer(&headers, &sender) || !st.book.may_write_to(&sender, now)) {
                st.book.settle(n);
                st.book.owe_skipped(n, false, leave_skipped);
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
                    st.book.owe_skipped(n, false, leave_skipped);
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
                st.book.owe_skipped(n, false, leave_skipped);
                st.book.save();
                continue;
            }

            // An answer goes to one thread. A mail of another one is not read along with
            // it: it stays in the mailbox as it is until the sender has his answer, also
            // when PUNI is closed before. (With very many, one answer for several is
            // better than none.)
            let thread = thread_of(&headers).unwrap_or_else(|| uid.clone());
            if st.threads.get(&sender) != Some(&thread) && st.book.has_room(n) && self.answers(&sender).await {
                st.book.wait(n);
                continue;
            }

            let (raw, cut) = match fetch_mail(im, &uid, &head, st.book.failures(n)).await {
                Ok(Some(mail)) => mail,
                // (Deleted meanwhile, or the server refuses to give it out.)
                Ok(None) => {
                    st.book.failed(n);
                    continue;
                }
                Err(e) => {
                    // The connection is of no use any more: what was read before
                    // is marked at the next look.
                    st.book.failed(n);
                    return Err(e.into());
                }
            };
            let msg = mime::parse(&raw);
            let date = msg.header("Date").unwrap_or("").trim().to_string();
            let body = mime::extract_text(&msg);
            let (saved, mut missing) = self.save_attachments(&msg, &uid, cut.is_none());
            let in_part = cut.is_some();
            missing.extend(cut);
            let mut meta = meta;
            meta["uid"] = json!(uid);
            meta["date"] = json!(date);
            let text = agent_text(&sender, &subject, &date, &body, s.max_body, &saved, &missing);
            let me: Arc<dyn Channel> = self.clone();
            if !self.ctx.receive(me, inbound(text, saved, meta)).await {
                st.book.look_again(n);
                continue;
            }
            // At once: what is being answered must not be answered again after a restart,
            // and is marked even when this look ends here. (One that was read only in
            // part is never deleted or moved: the rest of it is nowhere else.)
            st.book.settle(n);
            st.book.owe(n, s.mark_seen, leave && !in_part);
            st.book.save();
            st.threads.insert(sender.clone(), thread);
        }
        st.book.read_up_to(next);

        mark_read(im, &mut st.book, s.mark_seen).await?;
        for n in st.book.leaving() {
            // (It may have been noted before the owner has changed the settings.)
            let goes = if st.book.was_skipped(n) { leave_skipped } else { leave };
            // Not retried: MOVE/COPY may have worked even when the reply was lost.
            st.book.left(n);
            st.book.save();
            if goes {
                self.post_action(im, &n.to_string()).await?;
            }
        }
        Ok(())
    }

    /// Whether PUNI is at work on an answer for this sender. (Nobody waits for the end
    /// of a goal, which may go on for hours: that reads what comes in between.)
    async fn answers(&self, sender: &str) -> bool {
        let (state, session) = (&self.ctx.state, format!("{}:{sender}", self.ctx.name));
        sessions::is_running(state, &session).await && goals::read_goal(state, &session).is_none_or(|g| g.status != "active")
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

    /// Keeps the files the settings allow, and names the others with the reason:
    /// whoever answers the mail must not believe that there were none. `whole`:
    /// this is all of the mail.
    fn save_attachments(&self, msg: &mime::Part, uid: &str, whole: bool) -> (Vec<PathBuf>, Vec<String>) {
        let s = &self.s;
        let dir = self.ctx.media_dir();
        let (mut saved, mut missing) = (Vec::new(), Vec::new());
        for part in mime::attachments(msg) {
            let ctype = part.content_type().0;
            let allowed = s.allowed_types.iter().any(|p| glob_match(p, &ctype));
            // (The seal of a signed mail is a file only for its program.)
            if !allowed && ctype.ends_with("-signature") {
                continue;
            }
            let data = part.decoded();
            let name = part.filename().unwrap_or_else(|| "attachment".into());
            let why = if !whole {
                "the mail was not read whole".to_string()
            } else if s.allowed_types.is_empty() {
                "the setting \"Allowed attachment types\" (allowedAttachmentTypes) names no types, so no attachments are kept".into()
            } else if !allowed {
                "its type is not among the \"Allowed attachment types\" (allowedAttachmentTypes)".into()
            } else if data.len() as u64 > s.max_attachment_size {
                format!("the setting \"Max attachment size\" (maxAttachmentSize) allows {}", util::size_text(s.max_attachment_size))
            } else if saved.len() >= s.max_attachments {
                format!("the setting \"Max attachments per email\" (maxAttachmentsPerEmail) allows {}", s.max_attachments)
            } else {
                match util::save_bytes(&dir, &format!("{uid}_{name}"), &data) {
                    Ok(p) => {
                        saved.push(p);
                        continue;
                    }
                    Err(e) => e,
                }
            };
            let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
            let size = if whole { format!(", {}", util::size_text(data.len() as u64)) } else { String::new() };
            missing.push(format!("attachment: {name} ({ctype}{size}) — not kept: {why}"));
        }
        (saved, missing)
    }

    /// Reads a file to send along. The error says why it stays behind: in a word
    /// for whoever gets the mail, and in full for whoever sent it.
    fn attachment(&self, path: &Path, used: usize) -> Result<mime::Attachment, (&'static str, String)> {
        let s = &self.s;
        let unread = |e: std::io::Error| ("not sent", format!("cannot be read: {e}"));
        if used >= s.max_attachments {
            return Err(("too many attachments", format!("the setting maxAttachmentsPerEmail of the email channel allows {}", s.max_attachments)));
        }
        let meta = std::fs::metadata(path).map_err(unread)?;
        if !meta.is_file() {
            return Err(("not sent", "it is not a file".into()));
        }
        if s.max_attachment_size == 0 || meta.len() > s.max_attachment_size {
            let (size, most) = (util::size_text(meta.len()), util::size_text(s.max_attachment_size));
            return Err(("too large", format!("it has {size}, and the setting maxAttachmentSize of the email channel allows {most}")));
        }
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "attachment".into());
        let data = std::fs::read(path).map_err(unread)?;
        Ok(mime::Attachment { name, mime: util::mime_for(path).to_string(), data })
    }
}

/// What a mail belongs to: the first mail of its thread, by the ids it names.
fn thread_of(headers: &mime::Part) -> Option<String> {
    let first = |name: &str| headers.header(name).and_then(|h| h.split_whitespace().find(|s| s.starts_with('<') && s.ends_with('>'))).map(str::to_string);
    first("References").or_else(|| first("In-Reply-To")).or_else(|| first("Message-ID"))
}

/// Marks as read what was dealt with. A mail the server refuses to mark is tried
/// again at the next look. `wanted`: the settings still say so.
async fn mark_read(im: &mut imap::Imap, book: &mut state::Book, wanted: bool) -> Result<(), imap::Error> {
    for n in book.unmarked() {
        if !wanted || im.uid_store_flag(&n.to_string(), "\\Seen").await? {
            book.marked(n);
        }
    }
    Ok(())
}

/// The mail with this UID, or as much of it as can be had, and why that is not
/// all of it. One that is too large, or whose download has `failed` twice, is
/// asked only for its beginning, which is all of a small one; when that fails as
/// well, the `head` has to do, which is here already. `None`: the server has none
/// for us.
async fn fetch_mail(im: &mut imap::Imap, uid: &str, head: &[u8], failed: u8) -> Result<Option<(Vec<u8>, Option<String>)>, imap::Error> {
    if failed >= 2 * TRIES {
        return Ok(Some((head.to_vec(), Some("this mail could not be downloaded, in several tries: its text and its attachments are missing".into()))));
    }
    let size = im.uid_size(uid).await?;
    let why = match size {
        Some(n) if n > imap::MAX_LITERAL as u64 => format!("this mail is too large to be read: it has {}, and PUNI reads at most {}", util::size_text(n), util::size_text(imap::MAX_LITERAL as u64)),
        _ if failed >= TRIES => format!("the download of this mail{} has failed {failed} times", size.map(|n| format!(" ({})", util::size_text(n))).unwrap_or_default()),
        _ => {
            let raw = match im.uid_fetch(uid, "BODY.PEEK[]").await? {
                Some(raw) => Some(raw),
                None => im.uid_fetch(uid, "RFC822").await?,
            };
            return Ok(raw.map(|raw| (raw, None)));
        }
    };
    let raw = match im.uid_fetch(uid, BEGINNING).await? {
        // (Less than was asked for, and the server speaks of no more: that is the end.)
        Some(raw) if (head.len()..BEGINNING_BYTES).contains(&raw.len()) && size.is_none_or(|n| n <= BEGINNING_BYTES as u64) => return Ok(Some((raw, None))),
        Some(raw) => raw,
        None => head.to_vec(),
    };
    Ok(Some((raw, Some(format!("{why}; only its beginning was read, and none of its attachments was kept. The sender can send them in smaller mails, or as a link")))))
}

#[async_trait]
impl Channel for Email {
    /// `Lan <lan@x.com>` is the chat of that address.
    async fn chat_of(&self, to: &str, _buttons: bool) -> Option<String> {
        Some(normalize_address(to)).filter(|a| !a.is_empty())
    }

    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let s = &self.s;
        if !s.verify_spf && !s.verify_dkim {
            eprintln!("email: DKIM and SPF verification are both off; mail with a forged From is accepted");
        }
        let mailbox = format!("{}@{}/{}", s.imap_user.to_lowercase(), s.imap_host.to_lowercase(), s.mailbox);
        let mut st = PollState { book: state::Book::load(state::path(), &mailbox), ..Default::default() };
        loop {
            let result = tokio::select! {
                r = self.poll(&mut st) => r,
                _ = stop.wait() => return Ok(()),
            };
            let wait = match result {
                Ok(()) => {
                    st.failures = 0;
                    s.poll
                }
                Err(fail) => {
                    let wait = st.after(&fail, s.poll);
                    let (Fail::Fatal(e) | Fail::Refused(e) | Fail::Retry(e)) = fail;
                    let Some(wait) = wait else { return Err(e) };
                    eprintln!("email: {e}");
                    self.ctx.set_reconnecting(&e);
                    wait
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
        // (Also what a job, a trigger or another chat has PUNI say there, and to
        // people whose mail had no subject or who never wrote.)
        if !s.auto_reply && !msg.ordered {
            return Err(SendError::fatal(say!("\"Auto reply enabled\" is off in the settings of the channel", "mục \"Auto reply enabled\" đang tắt trong cài đặt của kênh")));
        }

        let mut parts = util::Parts::new();
        let mut attachments = Vec::new();
        let mut notes = Vec::new();
        for p in &msg.media {
            match self.attachment(p, attachments.len()) {
                Ok(a) => attachments.push(a),
                Err((note, why)) => {
                    let name = p.file_name().unwrap_or(p.as_os_str()).to_string_lossy();
                    notes.push(format!("[attachment: {name} - {note}]"));
                    parts.leave_out(p, why);
                }
            }
        }
        let mut body = msg.text.trim_end().to_string();
        for row in &msg.buttons {
            body.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        if !notes.is_empty() {
            if body.trim().is_empty() && attachments.is_empty() {
                return parts.end();
            }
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
            smtp::Error::Unknown(_) => util::unknown(&say!("The mail server", "Máy chủ gửi thư")),
            e => SendError::fatal(format!("email to {to}: {e}")),
        })?;
        parts.brought();
        parts.end()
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
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// The line breaks in the middle of the answer.
    const BREAKS: &str = "";

    /// A mailbox with the unread mails 10 and 11 of one thread, and the commands it got. What a
    /// command that begins so gets instead of its answer, once each: `faults`.
    async fn mailbox(mut faults: Vec<(&'static str, &'static str)>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = asked.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                let _ = w.write_all(b"* OK ready\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let (tag, cmd) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                    let looks = {
                        let mut log = log.lock().unwrap();
                        log.push(cmd.to_string());
                        log.iter().filter(|c| c.starts_with("SELECT")).count()
                    };
                    let uid = cmd.split(' ').nth(2).unwrap_or("");
                    let mail = format!("From: a@x.example\r\nSubject: hi\r\nMessage-ID: <{uid}@x.example>\r\nReferences: <1@x.example>\r\n\r\nHello {uid}\r\n");
                    let fault = faults.iter().position(|(c, _)| cmd.starts_with(c)).map(|i| faults.remove(i).1);
                    let reply = if fault == Some(BREAKS) {
                        let _ = w.write_all(format!("* 1 FETCH (UID {uid} BODY[] {{50000}}\r\nFrom: a@x").as_bytes()).await;
                        break;
                    } else if let Some(says) = fault {
                        format!("{tag} {says}\r\n")
                    } else if cmd.starts_with("SELECT") {
                        // (Both came just when the channel was switched on.)
                        let next = if looks == 1 { 10 } else { 12 };
                        format!("* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT {next}] ok\r\n{tag} OK done\r\n")
                    } else if cmd.starts_with("UID SEARCH") {
                        format!("* SEARCH 10 11\r\n{tag} OK done\r\n")
                    } else if cmd == "UID FETCH 12 (RFC822.SIZE)" {
                        format!("* 1 FETCH (UID 12 RFC822.SIZE 9000000)\r\n{tag} OK done\r\n")
                    } else if cmd.starts_with("UID FETCH 13 ") {
                        format!("{tag} NO not now\r\n")
                    } else if cmd.starts_with("UID FETCH") {
                        format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n{mail})\r\n{tag} OK done\r\n", mail.len())
                    } else {
                        format!("{tag} OK done\r\n")
                    };
                    if w.write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        });
        (port, asked)
    }

    /// The channel that reads this mailbox, and the folder of the test.
    fn reader(port: u16) -> (Arc<Email>, PathBuf) {
        let root = std::env::temp_dir().join(format!("punibot-email-slow-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut cfg = punibot_core::config::Config::default();
        cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
        let app = punibot_core::state::AppState::new(cfg.clone(), punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let section = json!({
            "consentGranted": true, "imapHost": "127.0.0.1", "imapPort": port, "imapUsername": "me@x.example", "imapPassword": "pw", "imapUseSsl": false,
            "smtpHost": "127.0.0.1", "smtpPort": port, "smtpUsername": "me@x.example", "smtpPassword": "pw", "autoReplyEnabled": false,
            "verifyDkim": false, "verifySpf": false, "allowFrom": ["a@x.example"],
        });
        let ctx = ChannelContext::new(app, "email", section.as_object().unwrap().clone(), &cfg);
        let s = Settings::load(&ctx).unwrap();
        (Arc::new(Email { ctx, s, pairing_sent: AtomicBool::new(false) }), root)
    }

    /// PUNI starts: what it knows of the mailbox stands in the file.
    fn start(root: &Path) -> PollState {
        PollState { book: state::Book::load(root.join("box.json"), "m"), ..Default::default() }
    }

    /// A mail whose download fails goes behind the others, and after two tries
    /// only its beginning is asked for, also when PUNI was started anew meanwhile.
    #[tokio::test]
    async fn a_mail_that_does_not_come_holds_up_no_other() {
        let (port, asked) = mailbox(vec![("UID FETCH 10 (BODY.PEEK[])", BREAKS); 2]).await;
        let (me, root) = reader(port);
        let start = || start(&root);
        let fetched = |uid: u32, item: &str| asked.lock().unwrap().iter().filter(|c| **c == format!("UID FETCH {uid} ({item})")).count();

        assert!(matches!(me.poll(&mut start()).await, Err(Fail::Retry(_))));
        assert_eq!((fetched(10, "BODY.PEEK[]"), fetched(11, "BODY.PEEK[]")), (1, 0));
        let mut st = start();
        assert!(matches!(me.poll(&mut st).await, Err(Fail::Retry(_))));
        assert_eq!((fetched(10, "BODY.PEEK[]"), fetched(11, "BODY.PEEK[]")), (2, 1), "11 first");
        for _ in 0..2 {
            assert!(me.poll(&mut st).await.is_ok());
            assert_eq!((fetched(10, "BODY.PEEK[]"), fetched(11, "BODY.PEEK[]"), fetched(10, BEGINNING)), (2, 1, 1));
        }
        for uid in [10, 11] {
            assert!(asked.lock().unwrap().contains(&format!("UID STORE {uid} +FLAGS (\\Seen)")), "{uid} is marked");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The line breaks at the mail behind one that was delivered: that one is
    /// marked and moved at the next look, once, also after a restart.
    #[tokio::test]
    async fn what_was_delivered_is_marked_although_the_look_broke_off() {
        let (port, asked) = mailbox(vec![("UID FETCH 11 (BODY.PEEK[HEADER])", BREAKS)]).await;
        let (me, root) = reader(port);
        let mut me = Arc::into_inner(me).unwrap();
        me.s.post_action = Some(PostAction::Move);
        me.s.move_mailbox = "Done".into();
        let me = Arc::new(me);
        let to_10 = || asked.lock().unwrap().iter().filter(|c| !c.contains("FETCH") && c.contains(" 10 ")).cloned().collect::<Vec<_>>();

        assert!(matches!(me.poll(&mut start(&root)).await, Err(Fail::Retry(_))));
        assert!(to_10().is_empty(), "the line is gone");
        let mut st = start(&root);
        for _ in 0..2 {
            assert!(me.poll(&mut st).await.is_ok());
            assert_eq!(to_10(), ["UID STORE 10 +FLAGS (\\Seen)", "UID COPY 10 \"Done\"", "UID STORE 10 +FLAGS (\\Deleted)"]);
        }
        let log = asked.lock().unwrap().clone();
        assert_eq!(log.iter().filter(|c| *c == "UID FETCH 10 (BODY.PEEK[])").count(), 1, "it is not read again: {log:?}");
        assert!(log.iter().any(|c| c == "UID COPY 11 \"Done\""), "{log:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The look breaks off behind a mail that was skipped, and the owner changes the
    /// settings meanwhile: what they say now is what happens to it.
    #[tokio::test]
    async fn a_skipped_mail_goes_only_when_the_settings_still_say_so() {
        let (seen, moved) = ("UID STORE 10 +FLAGS (\\Seen)", ["UID COPY 10 \"Done\"", "UID STORE 10 +FLAGS (\\Deleted)"]);
        for (stays, mark, expected) in [(false, true, vec![seen, moved[0], moved[1]]), (true, true, vec![seen]), (false, false, moved.to_vec()), (true, false, vec![])] {
            let (port, asked) = mailbox(vec![("UID FETCH 11 (BODY.PEEK[HEADER])", BREAKS)]).await;
            let (me, root) = reader(port);
            let mut me = Arc::into_inner(me).unwrap();
            me.s.post_action = Some(PostAction::Move);
            me.s.move_mailbox = "Done".into();
            me.s.ignore_skipped = false;
            // Whoever writes from the channel's own address is skipped.
            me.s.self_addresses.insert("a@x.example".into());
            let me = Arc::new(me);
            assert!(matches!(me.poll(&mut start(&root)).await, Err(Fail::Retry(_))));

            let mut me = Arc::into_inner(me).unwrap();
            me.s.ignore_skipped = stays;
            me.s.mark_seen = mark;
            assert!(Arc::new(me).poll(&mut start(&root)).await.is_ok());
            let to_10: Vec<String> = asked.lock().unwrap().iter().filter(|c| !c.contains("FETCH") && c.contains(" 10 ")).cloned().collect();
            assert_eq!(to_10, expected, "stays: {stays}, mark: {mark}");
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// Gmail with too many programs in the mailbox is asked again soon, one that
    /// does not say why seldom, and only a wrong password that is refused twice
    /// ends the channel.
    #[tokio::test]
    async fn a_refused_login_is_no_wrong_password() {
        let wrong = "NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)";
        // What the server says to each login, and after how many seconds the next one comes.
        let logins = [
            ("NO [ALERT] Too many simultaneous connections. (Failure)", Some(5)),
            ("NO LOGIN failed.", Some(120)),
            ("NO LOGIN failed.", Some(240)),
            (wrong, Some(60)),
            // (Then the password was right after all.)
            ("OK logged in", Some(0)),
            (wrong, Some(60)),
            ("NO [UNAVAILABLE] Temporary System Error", Some(60)),
            (wrong, None),
        ];
        let (port, _) = mailbox(logins.iter().map(|(says, _)| ("LOGIN", *says)).collect()).await;
        let (me, root) = reader(port);
        let mut st = start(&root);
        for (says, wait) in logins {
            let next = match me.poll(&mut st).await {
                Ok(()) => Some(Duration::ZERO),
                Err(fail) => st.after(&fail, Duration::from_secs(30)),
            };
            assert_eq!(next, wait.map(Duration::from_secs), "{says}");
        }
        // However long it goes on, somebody looks again within a quarter of an hour.
        let mut st = PollState { failures: 40, ..Default::default() };
        assert_eq!(st.after(&Fail::Refused("no".into()), Duration::from_secs(30)), Some(Duration::from_secs(900)));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The beginning of a small mail is all of it, and so are its attachments.
    #[tokio::test]
    async fn a_small_mail_is_whole_after_failed_downloads() {
        let (port, _) = mailbox(Vec::new()).await;
        let mut im = imap::Imap::connect("127.0.0.1", port, false).await.unwrap();
        let head = b"From: a@x.example\r\n\r\n";
        // 12: the server says that there is more. 13: it gives out nothing at all.
        for (uid, whole, there) in [("10", true, "Hello 10"), ("12", false, "Hello 12"), ("13", false, "From: a@x.example")] {
            let (raw, cut) = fetch_mail(&mut im, uid, head, TRIES).await.unwrap().unwrap();
            assert!(cut.is_none() == whole && String::from_utf8_lossy(&raw).contains(there), "{uid}: {cut:?}");
            if let Some(why) = cut {
                assert!(why.contains("has failed 2 times"), "{why}");
            }
        }
        // Only the head was read.
        assert!(fetch_mail(&mut im, "10", head, 2 * TRIES).await.unwrap().unwrap().1.is_some());
    }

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
        let t = agent_text("a@x", "Hi", "today", "", 100, &[], &[]);
        assert!(t.starts_with("[EMAIL-CONTEXT] Email received.\nFrom: a@x\nSubject: Hi\nDate: today\n\n(empty email") && t.ends_with(')'), "{t}");
        // Files nobody kept are named, but not hundreds of them.
        let missing: Vec<String> = (0..25).map(|n| format!("attachment: {n}.pdf")).collect();
        let t = agent_text("a@x", "Hi", "today", "Hi", 100, &[], &missing);
        assert!(t.contains("\n[attachment: 19.pdf]\n[and 5 more]\n[What is named here") && !t.contains("20.pdf"), "{t}");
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
