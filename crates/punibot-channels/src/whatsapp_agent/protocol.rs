//! Wire parsing and error classification for the WhatsApp Agent Platform
//! (ported from nanobot's `whatsapp_agent/protocol.py`).
//!
//! Everything here is a pure function over untrusted response data: a shape
//! change degrades to "no messages", never to a panic.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;

pub const API_BASE: &str = "https://api.whatsapp.com/agent/v1";
/// Sent as `User-Agent` on every request.
pub const USER_AGENT: &str = "punibot-whatsapp-agent";

pub const TEXT_MAX_CHARS: usize = 4096;

/// Per-method rolling-window limits (requests per 60 s) from the
/// Developer Manual, section 6.
pub const RATE_LIMITS: &[(&str, usize)] = &[("messages", 12), ("statuses", 12), ("updates", 15), ("media", 12)];

pub const CODE_INVALID_TOKEN: i64 = 100;
pub const CODE_RATE_LIMITED: i64 = 130429;
pub const CODE_NOT_ACCEPTED: i64 = 131016;
pub const CODE_POLL_REPLACED: i64 = 1752041;

const MB: u64 = 1024 * 1024;

pub const ACCEPTED_UPLOAD_MIME: &[&str] = &[
    "image/jpeg",
    "image/png",
    "video/mp4",
    "video/3gpp",
    "audio/aac",
    "audio/mp4",
    "audio/mpeg",
    "audio/amr",
    "audio/ogg",
    "audio/opus",
    "application/pdf",
    "text/plain",
    "application/msword",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "image/webp",
    "application/octet-stream",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    Audio,
    Video,
    Document,
    Sticker,
    Reaction,
    Unknown,
}

impl Kind {
    fn parse(s: &str) -> Kind {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Kind::Text,
            "image" => Kind::Image,
            "audio" => Kind::Audio,
            "video" => Kind::Video,
            "document" => Kind::Document,
            "sticker" => Kind::Sticker,
            "reaction" => Kind::Reaction,
            _ => Kind::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Image => "image",
            Kind::Audio => "audio",
            Kind::Video => "video",
            Kind::Document => "document",
            Kind::Sticker => "sticker",
            Kind::Reaction => "reaction",
            Kind::Unknown => "unknown",
        }
    }

    pub fn is_media(self) -> bool {
        matches!(self, Kind::Image | Kind::Audio | Kind::Video | Kind::Document | Kind::Sticker)
    }

    /// Text used when a media message has no caption.
    pub fn placeholder(self) -> &'static str {
        match self {
            Kind::Image => "[image]",
            Kind::Video => "[video]",
            Kind::Sticker => "[sticker]",
            Kind::Audio => "[voice note]",
            Kind::Document => "[document]",
            _ => "[attachment]",
        }
    }
}

/// Media handle attached to an inbound message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InboundMedia {
    pub media_id: String,
    pub mime_type: String,
    pub sha256: String,
    pub caption: String,
    pub filename: String,
    pub voice: bool,
    pub animated: bool,
}

/// One inbound message.
#[derive(Debug, Clone, PartialEq)]
pub struct InboundMessage {
    pub wamid: String,
    pub sender: String,
    pub timestamp: Option<i64>,
    pub kind: Kind,
    pub text: String,
    pub media: Option<InboundMedia>,
    /// Reply context: the quoted wamid and its author.
    pub context_id: String,
    pub context_from: String,
    pub reaction_to: String,
    pub reaction_emoji: String,
}

impl InboundMessage {
    /// Written by the creator, not echoed from the agent.
    pub fn is_user_authored(&self) -> bool {
        self.sender.starts_with("user:")
    }
}

/// A delivery or read receipt.
#[derive(Debug, Clone, PartialEq)]
pub struct InboundStatus {
    pub wamid: String,
    pub status: String,
    pub recipient: String,
    pub timestamp: Option<i64>,
}

/// One parsed `GET /updates` response.
#[derive(Debug, Clone, Default)]
pub struct PollBatch {
    pub messages: Vec<InboundMessage>,
    pub statuses: Vec<InboundStatus>,
    pub next_offset: Option<i64>,
    /// `wa_id` → profile name, from `contacts`.
    pub names: HashMap<String, String>,
}

/// A classified failure from any endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub status: u16,
    pub code: i64,
    pub message: String,
    pub details: String,
    pub fbtrace_id: String,
    /// Media endpoints share 400/100 between a bad token, an unknown or
    /// expired media id and a length cap, so a 400 there is not an auth error.
    pub media_endpoint: bool,
}

impl ApiError {
    /// The token was rotated or revoked. A missing/malformed header gives
    /// 401/190; a present but invalid token gives 400/100 (not 401).
    pub fn invalid_token(&self) -> bool {
        if self.status == 401 {
            return true;
        }
        if self.media_endpoint {
            return false;
        }
        self.status == 400 && self.code == CODE_INVALID_TOKEN && !self.is_length_rejection()
    }

    /// 400/100 is also used for over-length fields; `message` is then the
    /// bare field name.
    fn is_length_rejection(&self) -> bool {
        matches!(self.status, 400 | 404) && matches!(self.message.trim(), "text.body" | "text" | "caption" | "body")
    }

    /// Another process opened a newer poll for this agent.
    pub fn poll_replaced(&self) -> bool {
        self.status == 409 || self.code == CODE_POLL_REPLACED
    }

    pub fn rate_limited(&self) -> bool {
        self.status == 429 || self.code == CODE_RATE_LIMITED
    }

    /// An unchanged retry can succeed without duplicating: rate limits and
    /// 503/131016 (not accepted for delivery). A plain 500 is ambiguous.
    pub fn retryable(&self) -> bool {
        self.rate_limited() || self.code == CODE_NOT_ACCEPTED
    }

    /// The outcome is unknown; a retry may send a duplicate.
    pub fn ambiguous(&self) -> bool {
        self.status >= 500 && !self.retryable()
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {} code={}", self.status, self.code)?;
        if !self.fbtrace_id.is_empty() {
            write!(f, " fbtrace_id={}", self.fbtrace_id)?;
        }
        if !self.message.is_empty() {
            write!(f, " {}", self.message)?;
        }
        if !self.details.is_empty() {
            write!(f, " ({})", self.details)?;
        }
        Ok(())
    }
}

/// Extract the structured error from a non-2xx response body.
pub fn classify_error(status: u16, payload: &Value, media_endpoint: bool) -> ApiError {
    let error = payload.get("error").and_then(Value::as_object);
    let field = |k: &str| error.and_then(|e| e.get(k)).map(text).unwrap_or_default();
    ApiError {
        status,
        code: error.and_then(|e| e.get("code")).and_then(opt_int).unwrap_or(0),
        message: field("message"),
        details: error.and_then(|e| e.get("error_data")).and_then(|d| d.get("details")).map(text).unwrap_or_default(),
        fbtrace_id: field("fbtrace_id"),
        media_endpoint,
    }
}

/// Parse a 200 `GET /updates` body.
pub fn parse_poll_batch(payload: &Value) -> PollBatch {
    let Some(obj) = payload.as_object() else { return PollBatch::default() };
    let mut batch = PollBatch { next_offset: obj.get("next_offset").and_then(opt_int), ..Default::default() };
    for value in change_values(obj) {
        for c in value.get("contacts").and_then(Value::as_array).into_iter().flatten() {
            let id = c.get("wa_id").map(text).unwrap_or_default();
            let name = c.get("profile").and_then(|p| p.get("name")).map(text).unwrap_or_default();
            if !id.is_empty() && !name.is_empty() {
                batch.names.insert(id, name);
            }
        }
        batch.messages.extend(value.get("messages").and_then(Value::as_array).into_iter().flatten().filter_map(parse_message));
        batch.statuses.extend(value.get("statuses").and_then(Value::as_array).into_iter().flatten().filter_map(parse_status));
    }
    batch
}

fn change_values(payload: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    let mut out = Vec::new();
    for entry in payload.get("entry").and_then(Value::as_array).into_iter().flatten() {
        for change in entry.get("changes").and_then(Value::as_array).into_iter().flatten() {
            if let Some(v) = change.get("value").and_then(Value::as_object) {
                out.push(v);
            }
        }
    }
    out
}

/// Parse one inbound message object.
pub fn parse_message(raw: &Value) -> Option<InboundMessage> {
    let m = raw.as_object()?;
    let wamid = m.get("id").map(text).unwrap_or_default();
    let sender = m.get("from").map(text).unwrap_or_default();
    if wamid.is_empty() || sender.is_empty() {
        return None;
    }
    let kind = Kind::parse(&m.get("type").map(text).unwrap_or_default());
    let mut msg = InboundMessage {
        wamid,
        sender,
        timestamp: m.get("timestamp").and_then(opt_int),
        kind,
        text: String::new(),
        media: None,
        context_id: String::new(),
        context_from: String::new(),
        reaction_to: String::new(),
        reaction_emoji: String::new(),
    };
    match kind {
        Kind::Text => msg.text = m.get("text").and_then(|t| t.get("body")).map(text).unwrap_or_default(),
        Kind::Reaction => {
            if let Some(r) = m.get("reaction").and_then(Value::as_object) {
                msg.reaction_to = r.get("message_id").map(text).unwrap_or_default();
                // An empty emoji means the reaction was removed.
                msg.reaction_emoji = r.get("emoji").map(text).unwrap_or_default();
            }
        }
        k if k.is_media() => msg.media = parse_media(k, m.get(k.as_str())),
        _ => {}
    }
    if let Some(c) = m.get("context").and_then(Value::as_object) {
        // Inbound quotes use `id`; outbound quoting uses `message_id`.
        msg.context_id = c.get("id").map(text).unwrap_or_default();
        msg.context_from = c.get("from").map(text).unwrap_or_default();
    }
    Some(msg)
}

fn parse_media(kind: Kind, payload: Option<&Value>) -> Option<InboundMedia> {
    let m = payload?.as_object()?;
    let media_id = m.get("id").map(text).unwrap_or_default();
    if media_id.is_empty() {
        return None;
    }
    let flag = |k: &str| m.get(k).is_some_and(|v| v.as_bool().unwrap_or(false));
    Some(InboundMedia {
        media_id,
        mime_type: normalize_mime(&m.get("mime_type").map(text).unwrap_or_default()),
        sha256: m.get("sha256").map(text).unwrap_or_default(),
        caption: m.get("caption").map(text).unwrap_or_default(),
        filename: m.get("filename").map(text).unwrap_or_default(),
        voice: kind == Kind::Audio && flag("voice"),
        animated: flag("animated"),
    })
}

/// Parse one delivery or read receipt.
pub fn parse_status(raw: &Value) -> Option<InboundStatus> {
    let r = raw.as_object()?;
    let wamid = r.get("id").map(text).unwrap_or_default();
    let status = r.get("status").map(text).unwrap_or_default();
    if wamid.is_empty() || !matches!(status.as_str(), "delivered" | "read") {
        return None;
    }
    Some(InboundStatus {
        wamid,
        status,
        recipient: r.get("recipient_id").map(text).unwrap_or_default(),
        timestamp: r.get("timestamp").and_then(opt_int),
    })
}

/// Strip parameters, lowercase, apply platform aliases.
pub fn normalize_mime(mime: &str) -> String {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "audio/x-m4a" => "audio/mp4".into(),
        "audio/x-hx-aac-adts" => "audio/aac".into(),
        "image/jpg" => "image/jpeg".into(),
        _ => base,
    }
}

/// Upload size cap for a message kind.
pub fn media_limit_for(kind: Kind) -> u64 {
    match kind {
        Kind::Sticker => 500 * 1024,
        Kind::Image => 5 * MB,
        _ => 16 * MB,
    }
}

/// The sendable message kind for a MIME type.
pub fn outbound_kind_for_mime(mime: &str) -> Kind {
    let mime = normalize_mime(mime);
    if mime == "image/webp" {
        Kind::Sticker
    } else if mime.starts_with("image/") {
        Kind::Image
    } else if mime.starts_with("video/") {
        Kind::Video
    } else if mime.starts_with("audio/") {
        Kind::Audio
    } else {
        Kind::Document
    }
}

/// MIME type from a file name (the formats the platform knows, then the
/// shared table).
pub fn mime_for_path(path: &Path) -> String {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let m = match ext.as_str() {
        "3gp" | "3gpp" => "video/3gpp",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",
        "amr" => "audio/amr",
        "opus" => "audio/opus",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        _ => crate::util::mime_for(path),
    };
    normalize_mime(m)
}

/// A file extension (with the dot) for a MIME type.
pub fn extension_for_mime(mime: &str) -> &'static str {
    match normalize_mime(mime).as_str() {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "video/mp4" => ".mp4",
        "video/3gpp" => ".3gp",
        "audio/aac" => ".aac",
        "audio/mp4" => ".m4a",
        "audio/mpeg" => ".mp3",
        "audio/amr" => ".amr",
        "audio/ogg" => ".ogg",
        "audio/opus" => ".opus",
        "application/pdf" => ".pdf",
        "text/plain" => ".txt",
        "application/msword" => ".doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        "application/vnd.ms-excel" => ".xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => ".xlsx",
        "application/vnd.ms-powerpoint" => ".ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => ".pptx",
        _ => ".bin",
    }
}

/// Whether `content` matches the platform digest (Base64 inbound, hex in
/// metadata). An unparseable digest is not a mismatch.
pub fn digest_matches(expected: &str, content: &[u8]) -> bool {
    use base64::Engine;
    let expected = expected.trim();
    if expected.is_empty() {
        return true;
    }
    let want = if expected.len() == 64 && expected.chars().all(|c| c.is_ascii_hexdigit()) {
        hex_decode(expected)
    } else {
        base64::engine::general_purpose::STANDARD.decode(expected).ok()
    };
    let Some(want) = want else { return true };
    ring::digest::digest(&ring::digest::SHA256, content).as_ref() == want.as_slice()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A string field: strings trimmed, numbers as text, everything else "".
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// An integer from a number or a numeric string (64-bit, exact).
fn opt_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn poll_body(messages: Value, statuses: Value, next_offset: Value) -> Value {
        json!({
            "object": "whatsapp_agent_platform",
            "entry": [{ "id": "123456789", "changes": [{ "field": "messages", "value": {
                "messaging_product": "whatsapp",
                "contacts": [{ "wa_id": "user:55", "profile": { "name": "Alex" } }],
                "messages": messages, "statuses": statuses,
            }}]}],
            "next_offset": next_offset,
        })
    }

    #[test]
    fn parses_text_message_with_quote_context() {
        let batch = parse_poll_batch(&poll_body(
            json!([{ "from": "user:55", "id": "wamid.1", "timestamp": "1736844652", "type": "text",
                     "text": { "body": "Hello agent" }, "context": { "id": "wamid.q", "from": "agent:9" } }]),
            json!([]),
            json!(1287),
        ));
        assert_eq!(batch.next_offset, Some(1287));
        assert_eq!(batch.names.get("user:55").map(String::as_str), Some("Alex"));
        let m = &batch.messages[0];
        assert_eq!((m.wamid.as_str(), m.sender.as_str(), m.timestamp), ("wamid.1", "user:55", Some(1736844652)));
        assert_eq!(m.text, "Hello agent");
        assert_eq!((m.context_id.as_str(), m.context_from.as_str()), ("wamid.q", "agent:9"));
        assert!(m.is_user_authored());
    }

    #[test]
    fn parses_media_kinds() {
        let cases = [
            ("image", json!({ "id": "m1", "mime_type": "image/jpeg", "caption": "look" })),
            ("video", json!({ "id": "m2", "mime_type": "video/mp4" })),
            ("document", json!({ "id": "m3", "mime_type": "application/pdf", "filename": "r.pdf" })),
            ("sticker", json!({ "id": "m4", "mime_type": "image/webp", "animated": false })),
        ];
        for (kind, payload) in cases {
            let m = parse_message(&json!({ "from": "user:55", "id": "w", "timestamp": "1", "type": kind, kind: payload })).unwrap();
            assert_eq!(m.kind.as_str(), kind);
            let media = m.media.unwrap();
            assert_eq!(media.media_id, payload["id"].as_str().unwrap());
            if kind == "image" {
                assert_eq!(media.caption, "look");
            }
            if kind == "document" {
                assert_eq!(media.filename, "r.pdf");
            }
        }
    }

    #[test]
    fn voice_key_marks_only_audio_notes() {
        let voice = parse_message(&json!({ "from": "user:55", "id": "w1", "timestamp": "1", "type": "audio",
            "audio": { "id": "m1", "mime_type": "audio/ogg; codecs=opus", "voice": true } }))
        .unwrap();
        let file = parse_message(&json!({ "from": "user:55", "id": "w2", "timestamp": "1", "type": "audio",
            "audio": { "id": "m2", "mime_type": "audio/mpeg" } }))
        .unwrap();
        assert!(voice.media.as_ref().unwrap().voice);
        assert_eq!(voice.media.unwrap().mime_type, "audio/ogg");
        assert!(!file.media.unwrap().voice);
    }

    #[test]
    fn empty_reaction_emoji_means_removed() {
        let m = parse_message(&json!({ "from": "user:55", "id": "w1", "timestamp": "1", "type": "reaction",
            "reaction": { "message_id": "wamid.x", "emoji": "" } }))
        .unwrap();
        assert_eq!(m.kind, Kind::Reaction);
        assert_eq!((m.reaction_to.as_str(), m.reaction_emoji.as_str()), ("wamid.x", ""));
    }

    #[test]
    fn poll_can_return_statuses_without_messages() {
        let batch = parse_poll_batch(&poll_body(
            json!([]),
            json!([{ "id": "wamid.s", "status": "delivered", "recipient_id": "user:55", "timestamp": "1736844655" },
                   { "id": "wamid.t", "status": "failed" }]),
            json!("1287"),
        ));
        assert!(batch.messages.is_empty());
        assert_eq!(batch.statuses.iter().map(|s| s.status.as_str()).collect::<Vec<_>>(), ["delivered"]);
        assert_eq!(batch.next_offset, Some(1287));
    }

    #[test]
    fn next_offset_beyond_float_precision_is_preserved() {
        let offset: i64 = 9007199254740993;
        assert_eq!(parse_poll_batch(&poll_body(json!([]), json!([]), json!(offset))).next_offset, Some(offset));
        assert_eq!(parse_poll_batch(&poll_body(json!([]), json!([]), json!(offset.to_string()))).next_offset, Some(offset));
    }

    #[test]
    fn malformed_payloads_degrade_to_empty_batch() {
        assert!(parse_poll_batch(&Value::Null).messages.is_empty());
        assert_eq!(parse_poll_batch(&json!({ "entry": "nope" })).next_offset, None);
        assert!(parse_poll_batch(&json!({ "entry": [1, { "changes": [null, { "value": [] }] }] })).messages.is_empty());
        assert!(parse_message(&json!({ "type": "text" })).is_none());
        assert!(parse_message(&json!("x")).is_none());
        assert!(parse_status(&json!({ "id": "w", "status": "unknown" })).is_none());
        // A media message without an id has no media, but is still a message.
        let m = parse_message(&json!({ "from": "user:1", "id": "w", "type": "image", "image": { "mime_type": 5 } })).unwrap();
        assert!(m.media.is_none());
        assert_eq!(parse_message(&json!({ "from": "user:1", "id": "w", "type": "poll" })).unwrap().kind, Kind::Unknown);
    }

    #[test]
    fn mime_normalization_and_kinds() {
        assert_eq!(normalize_mime("audio/ogg; codecs=opus"), "audio/ogg");
        assert_eq!(normalize_mime("audio/x-m4a"), "audio/mp4");
        assert_eq!(normalize_mime("IMAGE/JPEG"), "image/jpeg");
        for (mime, kind) in [
            ("image/jpeg", Kind::Image),
            ("image/webp", Kind::Sticker),
            ("video/mp4", Kind::Video),
            ("audio/ogg", Kind::Audio),
            ("application/pdf", Kind::Document),
            ("application/octet-stream", Kind::Document),
        ] {
            assert_eq!(outbound_kind_for_mime(mime), kind, "{mime}");
        }
        assert_eq!(mime_for_path(Path::new("a.DOCX")), "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
        assert_eq!(mime_for_path(Path::new("a.jpeg")), "image/jpeg");
        assert_eq!(extension_for_mime("audio/ogg; codecs=opus"), ".ogg");
    }

    #[test]
    fn media_limits_match_the_documented_caps() {
        assert_eq!(media_limit_for(Kind::Image), 5 * MB);
        assert_eq!(media_limit_for(Kind::Sticker), 500 * 1024);
        assert_eq!(media_limit_for(Kind::Video), 16 * MB);
        assert_eq!(media_limit_for(Kind::Unknown), 16 * MB);
    }

    #[test]
    fn digests_in_base64_and_hex() {
        use base64::Engine;
        let data = b"hello";
        let hex = sha256_hex(data);
        let b64 = base64::engine::general_purpose::STANDARD.encode(ring::digest::digest(&ring::digest::SHA256, data).as_ref());
        assert!(digest_matches(&hex, data));
        assert!(digest_matches(&b64, data));
        assert!(!digest_matches(&hex, b"other"));
        assert!(!digest_matches(&b64, b"other"));
        assert!(digest_matches("", b"x"));
    }

    #[test]
    fn auth_errors() {
        assert!(classify_error(401, &json!({ "error": { "code": 190 } }), false).invalid_token());
        assert!(classify_error(400, &json!({ "error": { "code": 100, "message": "(#100) Invalid token" } }), false).invalid_token());
        // Over-length text is 400/100 with the bare field name.
        assert!(!classify_error(400, &json!({ "error": { "code": 100, "message": "text.body" } }), false).invalid_token());
        // Media endpoints: an expired id is not a bad token, a 401 still is.
        assert!(!classify_error(400, &json!({ "error": { "code": 100, "message": "unknown media id" } }), true).invalid_token());
        assert!(classify_error(401, &json!({ "error": { "code": 190 } }), true).invalid_token());
        assert!(!classify_error(400, &Value::Null, false).invalid_token());
    }

    #[test]
    fn only_confirmed_non_delivery_is_retryable() {
        assert!(classify_error(429, &json!({ "error": { "code": 130429 } }), false).retryable());
        assert!(classify_error(503, &json!({ "error": { "code": 131016 } }), false).retryable());
        let ambiguous = classify_error(500, &json!({ "error": { "code": 2 } }), false);
        assert!(!ambiguous.retryable() && ambiguous.ambiguous());
        let fatal = classify_error(400, &json!({ "error": { "code": "131009" } }), false);
        assert_eq!(fatal.code, 131009);
        assert!(!fatal.retryable() && !fatal.ambiguous());
        let replaced = classify_error(409, &json!({ "error": { "code": 1752041 } }), false);
        assert!(replaced.poll_replaced() && !replaced.retryable());
    }

    #[test]
    fn error_string_carries_code_and_trace_id() {
        let e = classify_error(500, &json!({ "error": { "code": 2, "message": "oops", "fbtrace_id": "AW7bqWj4" } }), false);
        let s = e.to_string();
        assert!(s.contains("code=2") && s.contains("fbtrace_id=AW7bqWj4") && s.contains("oops"), "{s}");
    }
}
