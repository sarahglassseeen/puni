//! Helpers shared by the drivers.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use punibot_core::channels::{send_with_retry, Channel, ChannelContext, Inbound, OutKind, Outbound, SendError, Target};
use punibot_core::{goals, say, sessions};
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[cfg(any(feature = "feishu", feature = "slack", feature = "mattermost"))]
#[path = "beside.rs"]
pub(crate) mod beside;

/// Reconnect delay after `attempt` consecutive failures: 1, 2, 4 … 60 s.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(6)).min(60))
}

/// A file name that is safe on Windows and unique in `dir`. A long one loses
/// letters in front of its ending: without `.pdf` nothing knows how to read it.
pub fn unique_path(dir: &Path, name_hint: &str) -> PathBuf {
    let clean: String = name_hint
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let clean = clean.trim_matches('.');
    let clean = if clean.is_empty() { "file".to_string() } else { shortened(clean, 80) };
    let id = uuid::Uuid::new_v4().simple().to_string();
    dir.join(format!("{}_{clean}", &id[..8]))
}

/// At most `most` characters of a file name, with its ending ("tar.gz" too).
fn shortened(name: &str, most: usize) -> String {
    if name.chars().count() <= most {
        return name.to_string();
    }
    let ending = |n: &str| n.rfind('.').map(|i| n[i..].to_string()).filter(|e| (2..=12).contains(&e.chars().count())).unwrap_or_default();
    let mut end = ending(name);
    if !end.is_empty() {
        let before = ending(&name[..name.len() - end.len()]);
        if before.eq_ignore_ascii_case(".tar") {
            end = format!("{before}{end}");
        }
    }
    let stem: String = name[..name.len() - end.len()].chars().take(most - end.chars().count()).collect();
    format!("{}{end}", stem.trim_end_matches(['.', '_', '-']))
}

/// What has become of a message: it waits or its files are being loaded, it was
/// called off, it goes to PUNI just now (which may first have to write down what
/// somebody has said), or all that is over.
const OPEN: u8 = 0;
const CALLED_OFF: u8 = 1;
const GOES_ON: u8 = 2;
const DONE: u8 = 3;
/// So long a stop word waits for a message that goes to PUNI just now.
const GOING: Duration = Duration::from_secs(60);

/// Hands the messages of a chat on one after the other, in the order they came:
/// a question must not overtake the file it is about, which takes its time to
/// load. Other chats do not wait.
#[derive(Default)]
pub struct InOrder(Mutex<HashMap<String, Line>>);

/// The messages of one chat: the last one, and what has become of them.
struct Line {
    last: JoinHandle<()>,
    open: Vec<Arc<AtomicU8>>,
}

/// The place of a message in its chat. A stop word also knows what was there
/// before it.
pub struct Place {
    own: Arc<AtomicU8>,
    before: Vec<Arc<AtomicU8>>,
}

impl Place {
    /// The place of a message that is alone in its chat.
    #[cfg(test)]
    pub fn alone() -> Self {
        Self { own: Arc::new(AtomicU8::new(OPEN)), before: Vec::new() }
    }

    /// To be asked right before the message goes on to PUNI. False: it was called
    /// off while it waited or its files came.
    pub fn goes_on(&self) -> bool {
        moves(&self.own, GOES_ON)
    }

    /// Whether one of those before goes to PUNI just now.
    fn one_goes_on(&self) -> bool {
        self.before.iter().any(|message| message.load(Ordering::SeqCst) == GOES_ON)
    }

    /// Calls off what was there before. Whether there still was something.
    fn call_off(&self) -> bool {
        self.before.iter().filter(|message| moves(message, CALLED_OFF)).count() > 0
    }
}

/// Whether it still was open.
fn moves(message: &AtomicU8, to: u8) -> bool {
    message.compare_exchange(OPEN, to, Ordering::SeqCst, Ordering::SeqCst).is_ok()
}

impl InOrder {
    /// To be called for the messages as they come in. `words` is what this one
    /// says: whoever wants PUNI to stop is not kept waiting.
    pub fn run<F>(&self, chat: &str, words: &str, handle: impl FnOnce(Place) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut lines = self.0.lock().unwrap();
        lines.retain(|_, line| !line.last.is_finished());
        let own = Arc::new(AtomicU8::new(OPEN));
        if stops(words) {
            let before = lines.get(chat).map(|line| line.open.clone()).unwrap_or_default();
            tokio::spawn(handle(Place { own, before }));
            return;
        }
        let handle = handle(Place { own: own.clone(), before: Vec::new() });
        let (before, open) = lines.remove(chat).map(|line| (line.last, line.open)).unzip();
        let mut open: Vec<Arc<AtomicU8>> = open.unwrap_or_default();
        open.retain(|message| matches!(message.load(Ordering::SeqCst), OPEN | GOES_ON));
        open.push(own.clone());
        let last = tokio::spawn(async move {
            if let Some(before) = before {
                let _ = before.await;
            }
            if own.load(Ordering::SeqCst) == OPEN {
                handle.await;
            }
            own.store(DONE, Ordering::SeqCst);
        });
        lines.insert(chat.to_string(), Line { last, open });
    }
}

/// A stop word where nothing runs yet is about what was written before it and has
/// not gone on to PUNI: that is called off, and this is said. False: there is no
/// such thing, or the command has something else to end and says so itself. What
/// was written while PUNI worked stays then, as it does in the app. Only for
/// somebody who may write here and speaks to PUNI.
pub async fn calls_off(ctx: &ChannelContext, channel: &dyn Channel, msg: &Inbound, place: &Place) -> bool {
    let state = &ctx.state;
    let session = msg.session_key.clone().unwrap_or_else(|| format!("{}:{}", ctx.name, msg.chat_id));
    let cancels = msg.text.trim_start().to_ascii_lowercase().starts_with("/cancel_goal") && goals::read_goal(state, &session).is_some();
    if place.before.is_empty() || cancels {
        return false;
    }
    // (The turn of one that goes on just now is about to begin: that is to be stopped.)
    let until = Instant::now() + GOING;
    let mut runs = sessions::is_running(state, &session).await;
    while !runs && place.one_goes_on() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
        runs = sessions::is_running(state, &session).await;
    }
    if runs || !place.call_off() {
        return false;
    }
    state.user_wrote();
    let cfg = state.config.read().await.clone();
    let target = Target { chat_id: msg.chat_id.clone(), meta: msg.meta.clone() };
    let said = say!(
        "Stopped. Messages sent earlier that PUNI had not started on yet are skipped.",
        "Đã dừng. Những tin gửi trước đó mà PUNI chưa bắt đầu làm sẽ được bỏ qua."
    );
    if let Err(e) = send_with_retry(&cfg, channel, &Outbound::text(target, said, OutKind::Command)).await {
        eprintln!("{}: reply to a stop word failed: {e}", ctx.name);
    }
    true
}

/// Whether these words are a command that ends what is running.
fn stops(words: &str) -> bool {
    let command = words.split_whitespace().next().and_then(|w| w.split('@').next()).unwrap_or("");
    ["/stop", "/cancel_goal"].iter().any(|c| command.eq_ignore_ascii_case(c))
}

/// Longest a message waits, in all, for a platform that has had enough for now.
const PATIENCE: Duration = Duration::from_secs(90);

/// Does it again after the time the platform asked for. Only for answers that
/// say how long to wait (`retry_after`): nothing was sent then, so nothing can
/// come twice.
pub async fn patiently<T, F, Fut>(mut f: F) -> Result<T, SendError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, SendError>>,
{
    let mut left = PATIENCE;
    for _ in 0..8 {
        match f().await {
            Err(SendError { retry_after: Some(wait), .. }) if wait <= left => {
                // (Not at the very moment it said, and never without a pause.)
                let wait = (wait + Duration::from_millis(100)).max(Duration::from_millis(300));
                left = left.saturating_sub(wait);
                tokio::time::sleep(wait).await;
            }
            r => return r,
        }
    }
    f().await
}

/// Pauses before a part of a message is tried once more, and again.
const AGAIN: [u64; 2] = [1, 3];

/// A message that goes out in parts: files, and pieces of its text. While none
/// of them has arrived, `send_with_retry` may send all of it again. Once one has,
/// that would bring it twice: from then on each part is tried again by itself,
/// here. What does not go in the end is told to whoever sent it. A part that may
/// have arrived ([`unknown`]) counts like one that has, but the others still go:
/// nobody would say that they did not.
///
/// ```ignore
/// let mut parts = Parts::new();
/// while parts.file(path, self.post_file(path).await).await {}
/// while parts.piece(text, self.post_text(text).await).await? {}
/// parts.end()
/// ```
pub struct Parts<'a> {
    /// How many have arrived, and the last words that went out.
    there: usize,
    said: String,
    /// Some may have arrived as well: what was said of the first of them, and the
    /// last words of each piece of the text among them.
    unsure: Option<String>,
    doubtful: Vec<String>,
    left_out: Vec<(&'a Path, String)>,
    /// How often the part whose turn it is has failed, and since when it is tried.
    failed: usize,
    since: Instant,
}

impl<'a> Parts<'a> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self { there: 0, said: String::new(), unsure: None, doubtful: Vec::new(), left_out: Vec::new(), failed: 0, since: Instant::now() }
    }

    /// What came of sending this piece of the text. `true`: it is to be sent once
    /// more, now that a pause has passed.
    pub async fn piece(&mut self, text: &str, sent: Result<(), SendError>) -> Result<bool, SendError> {
        let Err(e) = sent else {
            self.said(text);
            return Ok(false);
        };
        if is_unknown(&e) {
            // (When the connection is gone as well, the next piece finds that out.)
            self.unsure.get_or_insert(e.message);
            self.said = last_words(text);
            self.doubtful.push(self.said.clone());
            self.next();
            return Ok(false);
        }
        if self.begun() && self.once_more(&e).await {
            return Ok(true);
        }
        Err(self.cut_off(e))
    }

    /// The same for a file. One that does not go is left out: the others and the
    /// words go all the same.
    pub async fn file(&mut self, path: &'a Path, sent: Result<(), SendError>) -> bool {
        let Err(e) = sent else {
            self.brought();
            return false;
        };
        if self.once_more(&e).await {
            return true;
        }
        if is_unknown(&e) {
            self.unsure.get_or_insert(e.message.clone());
        }
        self.leave_out(path, e.message);
        false
    }

    /// (A file that takes minutes to fail is not worth three times that.)
    async fn once_more(&mut self, e: &SendError) -> bool {
        let Some(pause) = AGAIN.get(self.failed).copied().filter(|_| e.retryable && self.since.elapsed() < PATIENCE) else { return false };
        self.failed += 1;
        let wait = e.retry_after.unwrap_or(Duration::from_secs(pause));
        tokio::time::sleep(wait.clamp(Duration::from_millis(300), Duration::from_secs(60))).await;
        true
    }

    fn next(&mut self) {
        (self.failed, self.since) = (0, Instant::now());
    }

    /// Whether any part has arrived, or may have: all of it must not go again.
    pub fn begun(&self) -> bool {
        self.there > 0 || self.unsure.is_some()
    }

    /// A piece of the text has arrived.
    pub fn said(&mut self, text: &str) {
        self.said = last_words(text);
        self.brought();
    }

    /// Whether any of the text has arrived.
    pub fn has_said(&self) -> bool {
        !self.said.is_empty()
    }

    /// A file has arrived.
    pub fn brought(&mut self) {
        self.there += 1;
        self.next();
    }

    /// This file does not go, for the reason in `why`.
    pub fn leave_out(&mut self, path: &'a Path, why: impl Into<String>) {
        self.left_out.push((path, why.into()));
        self.next();
    }

    /// The error of a message whose next piece does not go. As long as nothing is
    /// there it stays what it is, and all of it may be sent again. (The model reads
    /// this, and the owner when it was an answer.)
    pub fn cut_off(&self, e: SendError) -> SendError {
        if !self.begun() {
            return e;
        }
        let (files, doubt) = (self.missing(), self.doubt());
        if !doubt.is_empty() {
            let end = &self.said;
            return SendError::fatal(say!(
                "Only the beginning of this message went out, up to \"{end}\": {e}{files}. What stands behind that was not sent, and can still be sent. It is not known whether the part that ends with {doubt} arrived, with any file sent along with it: do not send that again unasked",
                "Mới gửi đi phần đầu của tin này, đến chỗ \"{end}\": {e}{files}. Phần sau chỗ đó chưa được gửi, vẫn gửi tiếp được. Chưa biết phần kết thúc bằng {doubt} (kèm tệp gửi cùng, nếu có) có tới nơi không: đừng tự gửi lại phần ấy"
            ));
        }
        let there = match self.said.as_str() {
            "" if self.there == 0 => say!("The words of this message were not sent", "Phần chữ của tin này chưa được gửi"),
            "" => say!("Files of this message have arrived, but not its words", "Tệp của tin này đã tới, còn phần chữ thì chưa"),
            end => say!("Only the beginning of this message has arrived, up to \"{end}\"", "Mới tới phần đầu của tin này, đến chỗ \"{end}\""),
        };
        SendError::fatal(say!("{there}: {e}{files}. Do not send again what has arrived.", "{there}: {e}{files}. Đừng gửi lại phần đã tới."))
    }

    /// The files that were left out, each with the reason.
    fn files(&self) -> String {
        let named = |(path, why): &(&Path, String)| format!("{} ({why})", path.file_name().unwrap_or(path.as_os_str()).to_string_lossy());
        self.left_out.iter().map(named).collect::<Vec<_>>().join(", ")
    }

    fn missing(&self) -> String {
        let files = self.files();
        if files.is_empty() { files } else { say!("; without {files}", "; thiếu {files}") }
    }

    /// The pieces that may have arrived, by their last words.
    fn doubt(&self) -> String {
        self.doubtful.iter().map(|end| format!("\"{end}\"")).collect::<Vec<_>>().join(", ")
    }

    /// What `send` returns once every part has had its turn.
    pub fn end(self) -> Result<(), SendError> {
        let (files, missing, doubt) = (self.files(), self.missing(), self.doubt());
        match self.unsure {
            Some(_) if !doubt.is_empty() && self.there > 0 => Err(SendError::fatal(say!(
                "This message went out, but it is not known whether the part that ends with {doubt} arrived, with any file sent along with it: there was no answer{missing}. Do not send that again unasked; say so, or ask whether it came",
                "Tin này đã gửi đi, nhưng chưa biết phần kết thúc bằng {doubt} (kèm tệp gửi cùng, nếu có) có tới nơi không: bên kia không trả lời{missing}. Đừng tự gửi lại phần ấy; hãy nói rõ điều đó, hoặc hỏi xem bên kia nhận được chưa"
            ))),
            // (Nothing else is there: what was said of one piece goes for all.)
            Some(unsure) if !doubt.is_empty() => Err(SendError::fatal(format!("{unsure}{missing}"))),
            Some(_) if self.there == 0 => Err(SendError::fatal(say!("Not all of this is known to have arrived: {files}", "Chưa chắc tất cả đã tới nơi: {files}"))),
            _ if self.left_out.is_empty() => Ok(()),
            _ => Err(SendError::without_files(&self.left_out, self.there > 0)),
        }
    }
}

/// The end of a text, by which the reader finds the place again.
fn last_words(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let from = flat.char_indices().rev().nth(39).map_or(0, |(i, _)| i);
    flat[from..].to_string()
}

/// How long so many bytes may take: a minute, and as long as they need on a line
/// with half a megabit a second; but never more than a quarter of an hour.
pub fn time_for(bytes: u64) -> Duration {
    Duration::from_secs((60 + bytes / 64_000).min(900))
}

/// `who` has got something to send, and the answer never came. It may have
/// arrived, so it is not sent again: a slow file would come two or three times.
pub fn unknown(who: &str) -> SendError {
    SendError::fatal(say!(
        "{who} has got it, but never answered: it is not known whether it arrived. Do not send it again unasked; say so, or ask whether it came",
        "{who} đã nhận nhưng không trả lời: chưa biết có tới nơi không. Đừng tự gửi lại; hãy nói rõ điều đó, hoặc hỏi xem bên kia nhận được chưa"
    ))
}

/// Whether an error says that, whoever it was.
pub fn is_unknown(e: &SendError) -> bool {
    e.message.ends_with(&unknown("").message)
}

/// A size in words.
pub fn size_text(bytes: u64) -> String {
    if bytes < 1_000_000 { format!("{} KB", bytes.div_ceil(1000)) } else { format!("{:.1} MB", bytes as f64 / 1e6) }
}

/// Download `url` into `dir` (at most `max_bytes`). `auth` is sent as the
/// `Authorization` header when given.
pub async fn download(
    http: &reqwest::Client,
    url: &str,
    auth: Option<&str>,
    dir: &Path,
    name_hint: &str,
    max_bytes: u64,
) -> Result<PathBuf, String> {
    let mut req = http.get(url).timeout(Duration::from_secs(120));
    if let Some(a) = auth {
        req = req.header("Authorization", a);
    }
    let resp = req.send().await.map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {}", resp.status().as_u16()));
    }
    if resp.content_length().is_some_and(|n| n > max_bytes) {
        return Err(format!("file is larger than {max_bytes} bytes"));
    }
    let mut stream = resp.bytes_stream();
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("download failed: {e}"))?;
        data.extend_from_slice(&chunk);
        if data.len() as u64 > max_bytes {
            return Err(format!("file is larger than {max_bytes} bytes"));
        }
    }
    save_bytes(dir, name_hint, &data)
}

pub fn save_bytes(dir: &Path, name_hint: &str, data: &[u8]) -> Result<PathBuf, String> {
    let _ = std::fs::create_dir_all(dir);
    let path = unique_path(dir, name_hint);
    std::fs::write(&path, data).map_err(|e| format!("cannot save file: {e}"))?;
    Ok(path)
}

/// TLS for raw sockets (IMAP, SMTP): webpki roots, ring crypto.
pub fn tls_connector() -> tokio_rustls::TlsConnector {
    use tokio_rustls::rustls;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

/// The MIME type for a file name (for uploads).
pub fn mime_for(path: &Path) -> &'static str {
    match path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("ogg") | Some("oga") | Some("opus") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("md") | Some("log") => "text/plain",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

pub fn is_image(path: &Path) -> bool {
    mime_for(path).starts_with("image/")
}

/// A multipart file part read from disk.
pub fn file_part(path: &Path) -> Result<reqwest::multipart::Part, String> {
    let data = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
    reqwest::multipart::Part::bytes(data).file_name(name).mime_str(mime_for(path)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_file_name_keeps_its_ending() {
        let long = "Báo cáo tài chính hợp nhất quý bốn năm hai nghìn không trăm hai mươi sáu bản đã ký và đóng dấu";
        for (name, end) in [(format!("{long}.pdf"), ".pdf"), (format!("{long}.DOCX"), ".DOCX"), (format!("{long}.tar.gz"), ".tar.gz"), (long.to_string(), ""), ("ngắn.xlsx".into(), "ngắn.xlsx")] {
            let made = unique_path(Path::new("C:/x"), &name).file_name().unwrap().to_string_lossy().to_string();
            assert!(made.ends_with(end) && made.chars().count() <= 89, "{made}");
        }
        // What stands behind the last dot is no ending when it is a sentence.
        let odd = format!("v1.{}", "x".repeat(120));
        assert_eq!(shortened(&odd, 80).chars().count(), 80);
        assert!(unique_path(Path::new("C:/x"), "...").to_string_lossy().ends_with("_file"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_chat_is_read_in_order() {
        let (chats, read) = (InOrder::default(), Arc::new(Mutex::new(Vec::new())));
        let comes = |chat: &str, words: &'static str, takes: u64| {
            let read = read.clone();
            chats.run(chat, words, move |_| async move {
                tokio::time::sleep(Duration::from_secs(takes)).await;
                read.lock().unwrap().push(words);
            });
        };
        comes("a", "a file", 20);
        comes("a", "what is in it?", 0);
        comes("b", "another chat", 1);
        comes("a", "how do I /stop it?", 0);
        // (Of somebody who has no say here, or while PUNI works: nothing is called off.)
        comes("a", "/STOP@puni now", 0);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(*read.lock().unwrap(), ["/STOP@puni now", "another chat", "a file", "what is in it?", "how do I /stop it?"]);
        // Chats where all is done are forgotten.
        comes("c", "hello", 0);
        assert_eq!(chats.0.lock().unwrap().len(), 1);
        assert!(stops(" /cancel_goal") && !stops("/stopping") && !stops("") && !stops("/new"));
    }

    /// A file that still loads and the order behind it do not go on after the stop.
    /// What was handed on, stands in another chat or is written after it does.
    #[tokio::test(start_paused = true)]
    async fn a_stop_word_calls_off_what_waits() {
        let (chats, read) = (InOrder::default(), Arc::new(Mutex::new(Vec::new())));
        // `takes`: seconds to load it, or to see who has written it.
        let comes = |chat: &str, words: &'static str, takes: u64| {
            let read = read.clone();
            chats.run(chat, words, move |place| async move {
                tokio::time::sleep(Duration::from_secs(takes)).await;
                if stops(words) || place.goes_on() {
                    read.lock().unwrap().push((words, place.call_off()));
                }
            });
        };
        comes("a", "a file", 20);
        comes("a", "tidy up by it", 0);
        comes("a", "and tell Lan", 0);
        comes("b", "a file of b", 10);
        comes("b", "read it", 0);
        comes("a", "/cancel_goal", 1);
        comes("a", "what does it say?", 0);
        // The order in c was handed on by the time the stop there counts.
        comes("c", "a small file", 2);
        comes("c", "write the letter", 1);
        comes("c", "/stop", 4);
        tokio::time::sleep(Duration::from_secs(30)).await;
        let expected = [("/cancel_goal", true), ("a small file", false), ("write the letter", false), ("/stop", false), ("a file of b", false), ("read it", false), ("what does it say?", false)];
        assert_eq!(*read.lock().unwrap(), expected);
        // What somebody has said is on its way to PUNI, which first writes it down.
        let seen = Arc::new(Mutex::new(Vec::new()));
        chats.run("d", "a voice message", |place| async move {
            assert!(place.goes_on());
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        for after in [1, 6] {
            let seen = seen.clone();
            chats.run("d", "/stop", move |place| async move {
                tokio::time::sleep(Duration::from_secs(after)).await;
                seen.lock().unwrap().push((place.one_goes_on(), place.call_off()));
            });
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(*seen.lock().unwrap(), [(true, false), (false, false)]);
        // Nothing waits: nothing is called off.
        comes("a", "/stop", 0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(read.lock().unwrap().last(), Some(&("/stop", false)));
    }

    #[tokio::test(start_paused = true)]
    async fn only_what_has_not_arrived_is_sent_again() {
        punibot_core::island::set_lang("en");
        let failed = |retryable| Err(SendError { message: "HTTP 502".into(), retryable, retry_after: None });
        let (zip, pdf) = (Path::new("C:/x/ảnh.zip"), Path::new("C:/x/b.pdf"));
        // Nothing is there yet: all of it may be sent again, by whoever called.
        let mut parts = Parts::new();
        let e = parts.piece("Một", failed(true)).await.unwrap_err();
        assert!(e.retryable && e.message == "HTTP 502", "{e:?}");

        // Its beginning is there: the next piece is tried twice more, then no more.
        assert!(!parts.piece("Phần đầu\n\ncủa tin", Ok(())).await.unwrap() && parts.has_said());
        for _ in 0..2 {
            assert!(parts.piece("Phần hai", failed(true)).await.unwrap());
        }
        let e = parts.piece("Phần hai", failed(true)).await.unwrap_err();
        assert!(!e.retryable && e.message.contains("up to \"Phần đầu của tin\": HTTP 502"), "{e}");
        // What cannot work is not tried again, and each part has its own tries.
        parts.said("Phần hai");
        assert!(!parts.piece("Phần ba", failed(false)).await.unwrap_err().retryable);
        assert!(parts.piece("Phần ba", failed(true)).await.unwrap());

        // A file is tried again too, also as the first part, and then left out.
        let mut parts = Parts::new();
        assert!(parts.file(zip, failed(true)).await && parts.file(zip, failed(true)).await && !parts.file(zip, failed(true)).await);
        assert!(!parts.has_said() && parts.cut_off(SendError::retry("no net")).retryable);
        assert!(!parts.file(pdf, Ok(())).await);
        let e = parts.cut_off(SendError::retry("no net"));
        assert_eq!(e.message, "Files of this message have arrived, but not its words: no net; without ảnh.zip (HTTP 502). Do not send again what has arrived.");
        let e = parts.end().unwrap_err();
        assert!(e.went_out() && e.message.ends_with("without ảnh.zip (HTTP 502)"), "{e}");

        let mut parts = Parts::new();
        parts.leave_out(pdf, "it is empty");
        assert!(parts.end().unwrap_err().message.starts_with("Nothing was sent: b.pdf (it is empty)"));
        assert!(Parts::new().end().is_ok());
        // One that takes minutes to fail is tried once.
        let mut parts = Parts::new();
        tokio::time::advance(Duration::from_secs(120)).await;
        assert!(!parts.file(zip, failed(true)).await);
    }

    /// A part that may be there is not sent again, nor is the message with it. The
    /// others go all the same, or it is said which did not.
    #[tokio::test(start_paused = true)]
    async fn what_may_have_arrived_holds_nothing_back() {
        punibot_core::island::set_lang("en");
        let lost = || Err::<(), _>(unknown("NapCat"));
        let (zip, video) = (Path::new("C:/x/ảnh.zip"), Path::new("C:/x/video.mp4"));
        // The others arrive, each with its own tries.
        let mut parts = Parts::new();
        assert!(!parts.piece("Phần một", lost()).await.unwrap() && parts.begun());
        assert!(parts.piece("Phần hai", Err(SendError::retry("no net"))).await.unwrap());
        assert!(!parts.piece("Phần hai", Ok(())).await.unwrap());
        let e = parts.end().unwrap_err();
        assert!(!e.retryable && e.message.starts_with("This message went out, but it is not known whether the part that ends with \"Phần một\" arrived"), "{e}");

        // They do not: the reader knows from where on.
        let mut parts = Parts::new();
        parts.leave_out(zip, "it is empty");
        assert!(!parts.piece("Phần một", lost()).await.unwrap());
        let e = parts.piece("Phần hai", Err(SendError::fatal("no line"))).await.unwrap_err();
        assert!(e.message.starts_with("Only the beginning of this message went out, up to \"Phần một\": no line; without ảnh.zip (it is empty). What stands behind that was not sent, and can still be sent."), "{e}");
        assert!(!e.retryable && e.message.contains("whether the part that ends with \"Phần một\" arrived"), "{e}");

        // A message of one piece is as the platform left it.
        let mut parts = Parts::new();
        parts.leave_out(zip, "it is empty");
        assert!(!parts.piece("Một", lost()).await.unwrap());
        assert_eq!(parts.end().unwrap_err().message, format!("{}; without ảnh.zip (it is empty)", unknown("NapCat")));

        // A file is tried once, and does not go again with the words either.
        let mut parts = Parts::new();
        assert!(!parts.file(video, lost()).await && parts.begun());
        let e = parts.cut_off(SendError::retry("no net"));
        assert!(!e.retryable && e.message.starts_with("The words of this message were not sent: no net; without video.mp4 (NapCat has got it"), "{e}");
        parts.leave_out(zip, "it is empty");
        let e = parts.end().unwrap_err();
        assert!(!e.went_out() && e.message.starts_with("Not all of this is known to have arrived: video.mp4 (NapCat has got it") && e.message.ends_with(", ảnh.zip (it is empty)"), "{e}");
        let mut parts = Parts::new();
        assert!(!parts.file(video, lost()).await && !parts.piece("Một", Ok(())).await.unwrap());
        assert!(parts.end().unwrap_err().went_out());
    }

    #[test]
    fn a_large_file_has_more_time() {
        let mb = |n: u64| time_for(n * 1024 * 1024).as_secs();
        assert_eq!((time_for(0).as_secs(), mb(1), mb(15), mb(50), mb(5000)), (60, 76, 305, 879, 900));
        assert_eq!((size_text(1), size_text(340_200), size_text(2_000_000)), ("1 KB".into(), "341 KB".into(), "2.0 MB".into()));
    }

    #[tokio::test]
    async fn waits_as_long_as_the_platform_asks() {
        let mut calls = 0;
        let r = patiently(|| {
            calls += 1;
            let n = calls;
            async move { if n < 3 { Err(SendError { message: "429".into(), retryable: true, retry_after: Some(Duration::from_millis(10)) }) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r.unwrap(), 3);
        // Other errors, and a wait nobody would sit through, come back at once.
        for wait in [None, Some(Duration::from_secs(600))] {
            let mut calls = 0;
            let r: Result<(), _> = patiently(|| {
                calls += 1;
                async move { Err(SendError { message: "no".into(), retryable: true, retry_after: wait }) }
            })
            .await;
            assert!(r.is_err() && calls == 1);
        }
    }
}
