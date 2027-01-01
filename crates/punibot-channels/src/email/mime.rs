//! MIME: reading messages (headers, RFC 2047 words, multipart, transfer
//! encodings, charsets) and writing replies.

use base64::Engine;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;

const MAX_DEPTH: usize = 20;
const MAX_PARTS: usize = 500;

// ---------------------------------------------------------------------------
// Decoding helpers

/// Decode `bytes` in `charset`; unknown charsets are read as UTF-8 (lossy).
pub fn decode_charset(bytes: &[u8], charset: &str) -> String {
    const CP1252: [u16; 32] = [
        0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD,
        0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
    ];
    match charset.trim().trim_matches('"').to_ascii_lowercase().as_str() {
        "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "l1" | "iso_8859-1" => bytes.iter().map(|&b| b as char).collect(),
        "windows-1252" | "cp1252" | "x-cp1252" => bytes
            .iter()
            .map(|&b| if (0x80..0xA0).contains(&b) { char::from_u32(CP1252[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}') } else { b as char })
            .collect(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Lenient base64: ignores whitespace and junk, tolerates missing padding.
pub fn decode_base64(data: &[u8]) -> Vec<u8> {
    let clean: Vec<u8> = data.iter().copied().filter(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/').collect();
    let usable = clean.len() - clean.len() % 4 + if clean.len() % 4 >= 2 { clean.len() % 4 } else { 0 };
    let cfg = base64::engine::GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent);
    base64::engine::GeneralPurpose::new(&base64::alphabet::STANDARD, cfg).decode(&clean[..usable]).unwrap_or_default()
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// Quoted-printable; `underscore` decodes `_` as space (RFC 2047 Q).
pub fn decode_qp(data: &[u8], underscore: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'=' => {
                let rest = &data[i + 1..];
                if rest.starts_with(b"\r\n") {
                    i += 3;
                } else if rest.starts_with(b"\n") {
                    i += 2;
                } else if let (Some(h), Some(l)) = (rest.first().and_then(|&b| hex(b)), rest.get(1).and_then(|&b| hex(b))) {
                    out.push(h << 4 | l);
                    i += 3;
                } else {
                    // Trailing whitespace before a soft break, or a stray '='.
                    let ws = rest.iter().take_while(|b| **b == b' ' || **b == b'\t').count();
                    if rest[ws..].starts_with(b"\r\n") || rest[ws..].starts_with(b"\n") || ws == rest.len() {
                        i += 1 + ws + if rest[ws..].starts_with(b"\r\n") { 2 } else if ws < rest.len() { 1 } else { 0 };
                    } else {
                        out.push(b'=');
                        i += 1;
                    }
                }
            }
            b'_' if underscore => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn encoded_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"=\?([^?\s]+)\?([bBqQ])\?([^?\s]*)\?=").unwrap())
}

/// Decode RFC 2047 encoded words; whitespace between two words is dropped.
pub fn decode_words(value: &str) -> String {
    let re = encoded_word_re();
    let mut out = String::new();
    let mut last = 0;
    let mut prev_word_end: Option<usize> = None;
    for m in re.captures_iter(value) {
        let whole = m.get(0).unwrap();
        let between = &value[last..whole.start()];
        if !(prev_word_end == Some(last) && between.trim().is_empty()) {
            out.push_str(between);
        }
        let charset = m[1].split('*').next().unwrap_or("utf-8"); // RFC 2231 language suffix
        let bytes = if m[2].eq_ignore_ascii_case("b") { decode_base64(m[3].as_bytes()) } else { decode_qp(m[3].as_bytes(), true) };
        out.push_str(&decode_charset(&bytes, charset));
        last = whole.end();
        prev_word_end = Some(last);
    }
    out.push_str(&value[last..]);
    out
}

fn pct_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// `type/subtype; a=b; c="d"` → (lowercased value, params with lowercased
/// keys). RFC 2231 (`name*=utf-8''…`, `name*0=`) parameters are joined and
/// decoded.
pub fn parse_params(value: &str) -> (String, BTreeMap<String, String>) {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut esc = false;
    for c in value.chars() {
        if esc {
            cur.push(c);
            esc = false;
        } else if in_quote && c == '\\' {
            esc = true;
        } else if c == '"' {
            in_quote = !in_quote;
            cur.push(c);
        } else if c == ';' && !in_quote {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    let main = parts[0].trim().to_ascii_lowercase();
    let mut plain = BTreeMap::new();
    let mut ext: BTreeMap<String, Vec<(u32, bool, String)>> = BTreeMap::new();
    for p in &parts[1..] {
        let Some((k, v)) = p.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        let v = if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') { v[1..v.len() - 1].to_string() } else { v.to_string() };
        if let Some((name, rest)) = k.split_once('*') {
            let encoded = rest.ends_with('*') || rest.is_empty();
            let idx = rest.trim_end_matches('*').parse().unwrap_or(0);
            ext.entry(name.to_string()).or_default().push((idx, encoded, v));
        } else {
            plain.insert(k, v);
        }
    }
    for (name, mut segs) in ext {
        segs.sort_by_key(|s| s.0);
        let mut charset = String::from("utf-8");
        let mut bytes = Vec::new();
        for (i, (_, encoded, v)) in segs.iter().enumerate() {
            if *encoded {
                let mut v = v.as_str();
                if i == 0 {
                    let mut it = v.splitn(3, '\'');
                    if let (Some(cs), Some(_lang), Some(rest)) = (it.next(), it.next(), it.next()) {
                        if !cs.is_empty() {
                            charset = cs.to_string();
                        }
                        v = rest;
                    }
                }
                bytes.extend(pct_decode(v));
            } else {
                bytes.extend_from_slice(v.as_bytes());
            }
        }
        plain.insert(name, decode_charset(&bytes, &charset));
    }
    (main, plain)
}

// ---------------------------------------------------------------------------
// Parsing

#[derive(Debug, Default, Clone)]
pub struct Part {
    /// (name, unfolded raw value) in order.
    pub headers: Vec<(String, String)>,
    /// The body, still transfer-encoded.
    pub body: Vec<u8>,
    pub children: Vec<Part>,
}

fn split_head(raw: &[u8]) -> (&[u8], &[u8]) {
    if raw.starts_with(b"\r\n") {
        return (&[], &raw[2..]);
    }
    if raw.starts_with(b"\n") {
        return (&[], &raw[1..]);
    }
    let crlf = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| (i, i + 4));
    let lf = raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, i + 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => {
            let (h, s) = if a.0 < b.0 { a } else { b };
            (&raw[..h], &raw[s..])
        }
        (Some((h, s)), None) | (None, Some((h, s))) => (&raw[..h], &raw[s..]),
        (None, None) => (raw, &[]),
    }
}

pub fn parse_headers(head: &[u8]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in head.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line[0] == b' ' || line[0] == b'\t' {
            if let Some(last) = out.last_mut() {
                last.1.push_str(&String::from_utf8_lossy(line));
            }
            continue;
        }
        let text = String::from_utf8_lossy(line);
        if let Some((name, value)) = text.split_once(':') {
            let name = name.trim();
            if !name.is_empty() && !name.contains(' ') {
                out.push((name.to_string(), value.trim_start().to_string()));
            }
        }
    }
    out
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delim = format!("--{boundary}");
    let d = delim.as_bytes();
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    let mut pos = 0;
    while pos < body.len() {
        let end = body[pos..].iter().position(|&b| b == b'\n').map(|i| pos + i).unwrap_or(body.len());
        let line = &body[pos..end];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(d) {
            let close = rest.starts_with(b"--");
            if close || rest.iter().all(|b| b.is_ascii_whitespace()) {
                if let Some(s) = start {
                    let mut e = pos;
                    if e > s && body[e - 1] == b'\n' {
                        e -= 1;
                        if e > s && body[e - 1] == b'\r' {
                            e -= 1;
                        }
                    }
                    parts.push(&body[s..e.max(s)]);
                }
                if close {
                    return parts;
                }
                start = Some((end + 1).min(body.len()));
            }
        }
        pos = end + 1;
    }
    if let Some(s) = start {
        parts.push(&body[s.min(body.len())..]);
    }
    parts
}

pub fn parse(raw: &[u8]) -> Part {
    let mut count = 0;
    parse_at(raw, 0, &mut count)
}

fn parse_at(raw: &[u8], depth: usize, count: &mut usize) -> Part {
    *count += 1;
    let (head, body) = split_head(raw);
    let mut part = Part { headers: parse_headers(head), body: body.to_vec(), children: Vec::new() };
    if depth >= MAX_DEPTH || *count > MAX_PARTS {
        return part;
    }
    let (ctype, params) = part.content_type();
    if ctype.starts_with("multipart/") {
        if let Some(b) = params.get("boundary").filter(|b| !b.is_empty()) {
            part.children = split_multipart(body, b).into_iter().map(|p| parse_at(p, depth + 1, count)).collect();
        }
    } else if ctype == "message/rfc822" && part.disposition().as_deref() != Some("attachment") {
        let inner = part.decoded();
        part.children = vec![parse_at(&inner, depth + 1, count)];
    }
    part
}

impl Part {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
    }

    /// Decoded (RFC 2047) header text, "" when missing.
    pub fn header_text(&self, name: &str) -> String {
        self.header(name).map(|v| decode_words(v).trim().to_string()).unwrap_or_default()
    }

    pub fn content_type(&self) -> (String, BTreeMap<String, String>) {
        match self.header("Content-Type") {
            Some(v) => {
                let (t, p) = parse_params(v);
                if t.contains('/') { (t, p) } else { ("text/plain".into(), p) }
            }
            None => ("text/plain".into(), BTreeMap::new()),
        }
    }

    pub fn disposition(&self) -> Option<String> {
        self.header("Content-Disposition").map(|v| parse_params(v).0).filter(|d| !d.is_empty())
    }

    pub fn filename(&self) -> Option<String> {
        let from_disp = self.header("Content-Disposition").and_then(|v| parse_params(v).1.remove("filename"));
        from_disp.or_else(|| self.content_type().1.remove("name")).map(|n| decode_words(&n).trim().to_string()).filter(|n| !n.is_empty())
    }

    /// A file that stands between the lines of a mail (Apple Mail sends a PDF that
    /// way): it has a name, and is neither the text nor a picture the text shows.
    fn is_inline_file(&self) -> bool {
        let ctype = self.content_type().0;
        let shown = matches!(ctype.as_str(), "text/plain" | "text/html") || ctype.starts_with("image/") && self.header("Content-ID").is_some();
        !shown && !self.is_multipart() && self.children.is_empty() && self.filename().is_some()
    }

    pub fn is_multipart(&self) -> bool {
        self.content_type().0.starts_with("multipart/")
    }

    /// The body with its transfer encoding removed.
    pub fn decoded(&self) -> Vec<u8> {
        let cte = self.header("Content-Transfer-Encoding").map(|v| v.trim().to_ascii_lowercase()).unwrap_or_default();
        match cte.as_str() {
            "base64" => decode_base64(&self.body),
            "quoted-printable" => decode_qp(&self.body, false),
            _ => self.body.clone(),
        }
    }

    /// The decoded body as text in its charset.
    pub fn text(&self) -> String {
        let charset = self.content_type().1.get("charset").cloned().unwrap_or_else(|| "utf-8".into());
        decode_charset(&self.decoded(), &charset).replace("\r\n", "\n")
    }
}

/// Readable body text, as nanobot does it: text/plain parts (not
/// attachments) joined; text/html (tags stripped) only when there is no
/// plain text.
pub fn extract_text(msg: &Part) -> String {
    if !msg.is_multipart() && msg.children.is_empty() {
        let (ctype, _) = msg.content_type();
        if !ctype.starts_with("text/") {
            return String::new();
        }
        let t = msg.text();
        return if ctype == "text/html" { html_to_text(&t).trim().to_string() } else { t.trim().to_string() };
    }
    let mut plain = Vec::new();
    let mut html = Vec::new();
    let mut stack = vec![msg];
    while let Some(p) = stack.pop() {
        if p.disposition().as_deref() == Some("attachment") {
            continue;
        }
        if !p.children.is_empty() || p.is_multipart() {
            stack.extend(p.children.iter().rev());
            continue;
        }
        match p.content_type().0.as_str() {
            "text/plain" => plain.push(p.text()),
            "text/html" => html.push(p.text()),
            _ => {}
        }
    }
    if !plain.is_empty() {
        return plain.join("\n\n").trim().to_string();
    }
    if !html.is_empty() {
        return html_to_text(&html.join("\n\n")).trim().to_string();
    }
    String::new()
}

/// Every file in the mail, in order: the leaf parts with `Content-Disposition:
/// attachment`, and those between the lines.
pub fn attachments(msg: &Part) -> Vec<&Part> {
    let mut out = Vec::new();
    let mut stack = vec![msg];
    while let Some(p) = stack.pop() {
        if p.disposition().as_deref() == Some("attachment") || p.is_inline_file() {
            out.push(p);
        } else {
            stack.extend(p.children.iter().rev());
        }
    }
    out
}

fn html_res() -> &'static [Regex; 4] {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    RE.get_or_init(|| {
        [
            Regex::new(r"(?is)<(script|style)\b[^>]*>.*?</(script|style)\s*>").unwrap(),
            Regex::new(r"(?i)<\s*br\s*/?>").unwrap(),
            Regex::new(r"(?i)<\s*/\s*p\s*>").unwrap(),
            Regex::new(r"<[^>]+>").unwrap(),
        ]
    })
}

pub fn html_to_text(html: &str) -> String {
    let [script, br, p, tag] = html_res();
    let t = script.replace_all(html, "");
    let t = br.replace_all(&t, "\n");
    let t = p.replace_all(&t, "\n");
    let t = tag.replace_all(&t, "");
    unescape_html(&t)
}

pub fn unescape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '#')).map(|e| e + 1).unwrap_or(rest.len());
        let name = &rest[1..end];
        let ch = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ if name.starts_with("#x") || name.starts_with("#X") => u32::from_str_radix(&name[2..], 16).ok().and_then(char::from_u32),
            _ if name.starts_with('#') => name[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end..];
                if rest.starts_with(';') {
                    rest = &rest[1..];
                }
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Addresses

/// Drop `(comments)` outside quoted strings.
fn strip_comments(s: &str) -> String {
    let mut out = String::new();
    let (mut depth, mut quote, mut esc) = (0, false, false);
    for c in s.chars() {
        if esc {
            if depth == 0 {
                out.push(c);
            }
            esc = false;
        } else if c == '\\' && (quote || depth > 0) {
            esc = true;
            if depth == 0 {
                out.push(c);
            }
        } else if quote {
            out.push(c);
            quote = c != '"';
        } else if c == '"' && depth == 0 {
            quote = true;
            out.push(c);
        } else if c == '(' {
            depth += 1;
        } else if c == ')' && depth > 0 {
            depth -= 1;
        } else if depth == 0 {
            out.push(c);
        }
    }
    out
}

/// (display name, lowercased address) of a `From`-like header.
pub fn parse_addr(value: &str) -> (String, String) {
    let v = strip_comments(value);
    if let (Some(lt), Some(gt)) = (v.rfind('<'), v.rfind('>')) {
        if lt < gt {
            let name = v[..lt].trim().trim_matches('"').replace("\\\"", "\"");
            return (decode_words(&name).trim().to_string(), v[lt + 1..gt].trim().to_lowercase());
        }
    }
    (String::new(), v.trim().trim_matches(['<', '>']).trim().to_lowercase())
}

/// Exactly one mailbox: no list, no address-looking display name.
pub fn is_single_mailbox(value: &str) -> bool {
    // Remove quoted strings, then comments.
    let mut unquoted = String::new();
    let (mut quote, mut esc) = (false, false);
    for c in strip_comments(value).chars() {
        if esc {
            esc = false;
        } else if quote {
            if c == '\\' {
                esc = true;
            } else if c == '"' {
                quote = false;
            }
        } else if c == '"' {
            quote = true;
            unquoted.push('_');
        } else {
            unquoted.push(c);
        }
    }
    if quote || unquoted.contains(',') || unquoted.contains(';') {
        return false;
    }
    match (unquoted.matches('<').count(), unquoted.matches('>').count()) {
        (0, 0) => unquoted.matches('@').count() == 1,
        (1, 1) => {
            let lt = unquoted.find('<').unwrap_or(0);
            let gt = unquoted.find('>').unwrap_or(0);
            lt < gt && !unquoted[..lt].contains('@') && unquoted[gt + 1..].trim().is_empty() && unquoted[lt..gt].matches('@').count() == 1
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Writing

/// A header value: plain when ASCII, else UTF-8 B encoded words.
pub fn encode_header(s: &str) -> String {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return s.to_string();
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in s.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if chunk.len() + c.len_utf8() > 45 {
            words.push(std::mem::take(&mut chunk));
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(chunk);
    }
    words.iter().map(|w| format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(w))).collect::<Vec<_>>().join("\r\n ")
}

/// `Name <addr>` with the name encoded when needed.
pub fn encode_address(value: &str) -> String {
    let (name, addr) = parse_addr(value);
    if addr.is_empty() {
        return value.to_string();
    }
    if name.is_empty() {
        return addr;
    }
    if name.is_ascii() {
        format!("\"{}\" <{addr}>", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("{} <{addr}>", encode_header(&name))
    }
}

/// Quoted-printable for text with CRLF line breaks and lines of at most 76.
pub fn encode_qp(text: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        let line = line.strip_suffix('\r').unwrap_or(line).as_bytes();
        let mut len = 0;
        for (j, &b) in line.iter().enumerate() {
            let last = j + 1 == line.len();
            let enc = if (b == b' ' || b == b'\t') && !last || (33..=126).contains(&b) && b != b'=' { (b as char).to_string() } else { format!("={b:02X}") };
            if len + enc.len() > 75 {
                out.push_str("=\r\n");
                len = 0;
            }
            out.push_str(&enc);
            len += enc.len();
        }
    }
    out
}

pub fn wrap_base64(data: &[u8]) -> String {
    let b = base64::engine::general_purpose::STANDARD.encode(data);
    b.as_bytes().chunks(76).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("\r\n")
}

pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}

pub struct OutMail {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<Attachment>,
    /// `Auto-Submitted: auto-replied` (RFC 3834), for pairing replies.
    pub auto_reply: bool,
    pub message_id: String,
}

fn text_part_headers(body: &str) -> (String, String) {
    let plain = body.is_ascii() && body.lines().all(|l| l.len() <= 998);
    if plain {
        let crlf = body.replace("\r\n", "\n").replace('\n', "\r\n");
        ("Content-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: 7bit\r\n".into(), crlf)
    } else {
        ("Content-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: quoted-printable\r\n".into(), encode_qp(body))
    }
}

fn disposition_filename(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    if clean.is_ascii() {
        format!("filename=\"{}\"", clean.replace(['\\', '"'], "_"))
    } else {
        let pct: String = clean.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        format!("filename*=utf-8''{pct}")
    }
}

pub fn build(m: &OutMail) -> Vec<u8> {
    let mut h = String::new();
    h.push_str(&format!("From: {}\r\n", encode_address(&m.from)));
    h.push_str(&format!("To: {}\r\n", encode_address(&m.to)));
    h.push_str(&format!("Subject: {}\r\n", encode_header(&m.subject)));
    h.push_str(&format!("Date: {}\r\n", chrono::Utc::now().to_rfc2822()));
    h.push_str(&format!("Message-ID: {}\r\n", m.message_id));
    if let Some(irt) = &m.in_reply_to {
        h.push_str(&format!("In-Reply-To: {irt}\r\n"));
    }
    if !m.references.is_empty() {
        h.push_str(&format!("References: {}\r\n", m.references.join("\r\n ")));
    }
    if m.auto_reply {
        h.push_str("Auto-Submitted: auto-replied\r\n");
    }
    h.push_str("MIME-Version: 1.0\r\n");
    let (text_headers, text_body) = text_part_headers(&m.body);
    if m.attachments.is_empty() {
        h.push_str(&text_headers);
        h.push_str("\r\n");
        h.push_str(&text_body);
        h.push_str("\r\n");
        return h.into_bytes();
    }
    let boundary = format!("=_punibot_{}", uuid::Uuid::new_v4().simple());
    h.push_str(&format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n"));
    h.push_str(&format!("--{boundary}\r\n{text_headers}\r\n{text_body}\r\n"));
    for a in &m.attachments {
        h.push_str(&format!(
            "--{boundary}\r\nContent-Type: {}\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; {}\r\n\r\n{}\r\n",
            a.mime,
            disposition_filename(&a.name),
            wrap_base64(&a.data)
        ));
    }
    h.push_str(&format!("--{boundary}--\r\n"));
    h.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_words_and_charsets() {
        assert_eq!(decode_words("=?utf-8?b?5byg5LiJ?= <a@b.c>"), "张三 <a@b.c>");
        assert_eq!(decode_words("=?ISO-8859-1?Q?Caf=E9_cr=E8me?="), "Café crème");
        assert_eq!(decode_words("=?utf-8?q?a?= =?utf-8?q?b?= c"), "ab c");
        assert_eq!(decode_words("Re: plain"), "Re: plain");
        assert_eq!(decode_charset(&[0x93, b'h', b'i', 0x94, 0x80], "windows-1252"), "\u{201c}hi\u{201d}€");
        assert_eq!(decode_charset(b"caf\xe9", "latin1"), "café");
        assert_eq!(decode_charset("Hello 世界".as_bytes(), "unknown-charset"), "Hello 世界");
    }

    #[test]
    fn qp_and_base64() {
        assert_eq!(decode_qp(b"caf=C3=A9 =\r\nsoft=3Dx", false), "café soft=x".as_bytes());
        assert_eq!(decode_qp(b"a=\nb", false), b"ab");
        assert_eq!(decode_base64(b"aGVs\r\nbG8="), b"hello");
        assert_eq!(decode_base64(b"aGVsbG8"), b"hello");
        let long = "x".repeat(100) + " é";
        let enc = encode_qp(&long);
        assert!(enc.lines().all(|l| l.len() <= 76), "{enc}");
        assert_eq!(String::from_utf8(decode_qp(enc.as_bytes(), false)).unwrap(), long);
        assert_eq!(encode_qp("end \nx"), "end=20\r\nx");
    }

    #[test]
    fn params_rfc2231() {
        let (t, p) = parse_params("attachment; filename*=utf-8''%E6%96%87%E4%BB%B6.pdf");
        assert_eq!(t, "attachment");
        assert_eq!(p["filename"], "文件.pdf");
        let (_, p) = parse_params("application/pdf; name*0=\"long\"; name*1=\"name.pdf\"; charset=\"x;y\"");
        assert_eq!(p["name"], "longname.pdf");
        assert_eq!(p["charset"], "x;y");
    }

    const MULTI: &str = "From: Alice <alice@example.com>\r\nSubject: =?utf-8?B?SGVsbG8g4pyT?=\r\n\
Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\npreamble\r\n--outer\r\n\
Content-Type: multipart/alternative; boundary=inner\r\n\r\n--inner\r\nContent-Type: text/plain; charset=iso-8859-1\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\r\nCaf=E9 body\r\n--inner\r\nContent-Type: text/html\r\n\r\n<p>HTML</p>\r\n--inner--\r\n\
--outer\r\nContent-Type: application/pdf; name=doc.pdf\r\nContent-Disposition: attachment; filename=\"doc.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQ=\r\n--outer\r\nContent-Type: message/rfc822\r\nContent-Disposition: attachment\r\n\r\n\
Subject: fwd\r\n\r\nForwarded text\r\n--outer--\r\nepilogue\r\n";

    #[test]
    fn multipart_body_and_attachments() {
        let m = parse(MULTI.as_bytes());
        assert_eq!(m.header_text("subject"), "Hello ✓");
        assert_eq!(parse_addr(m.header("From").unwrap()), ("Alice".into(), "alice@example.com".into()));
        assert_eq!(extract_text(&m), "Café body");
        let atts = attachments(&m);
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0].filename().as_deref(), Some("doc.pdf"));
        assert_eq!(atts[0].decoded(), b"%PDF-1.4");
        assert_eq!(atts[1].content_type().0, "message/rfc822");
    }

    #[test]
    fn files_between_the_lines_are_attachments() {
        let part = |headers: &str| format!("--b\r\n{headers}\r\n\r\nxx\r\n");
        let raw = [
            "Content-Type: multipart/mixed; boundary=b\r\n\r\n".to_string(),
            part("Content-Type: text/plain"),
            part("Content-Type: application/pdf; name=a.pdf\r\nContent-Disposition: inline; filename=a.pdf"),
            part("Content-Type: text/csv; name=b.csv"),
            // A logo in a signature, a text, and something without a name.
            part("Content-Type: image/png; name=logo.png\r\nContent-ID: <logo@x>\r\nContent-Disposition: inline"),
            part("Content-Type: text/plain; name=note.txt\r\nContent-Disposition: inline"),
            part("Content-Type: text/calendar"),
            part("Content-Type: image/jpeg\r\nContent-Disposition: inline; filename=c.jpg"),
        ];
        let m = parse(format!("{}--b--\r\n", raw.concat()).as_bytes());
        assert_eq!(attachments(&m).iter().filter_map(|p| p.filename()).collect::<Vec<_>>(), ["a.pdf", "b.csv", "c.jpg"]);
        assert_eq!(extract_text(&m), "xx\n\nxx");
    }

    #[test]
    fn html_only_and_header_folding() {
        let raw = b"Subject: a\r\n  folded\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<style>p{}</style><p>One &amp; two</p><br/>three&#33; &lt;x&gt; &unknown;";
        let m = parse(raw);
        assert_eq!(m.header("subject"), Some("a  folded"));
        assert_eq!(extract_text(&m), "One & two\n\nthree! <x> &unknown;");
        let lf = parse(b"Content-Type: multipart/alternative; boundary=b\n\n--b\nContent-Type: text/html\n\n<b>Hi</b>\n--b--\n");
        assert_eq!(extract_text(&lf), "Hi");
        assert_eq!(extract_text(&parse(b"Content-Type: application/pdf\r\n\r\nxx")), "");
    }

    #[test]
    fn addresses() {
        assert_eq!(parse_addr("\"Bob, Jr\" <Bob@Example.COM> (work)").1, "bob@example.com");
        assert_eq!(parse_addr("bob@example.com").1, "bob@example.com");
        assert!(is_single_mailbox("José <alice@example.com>"));
        assert!(is_single_mailbox("\"张三, x@y\" <alice@example.com>"));
        assert!(is_single_mailbox("alice@example.com"));
        assert!(!is_single_mailbox("alice@example.com, mallory@attacker.example"));
        assert!(!is_single_mailbox("alice@example.com <mallory@attacker.example>"));
        assert_eq!(encode_address("Bot <bot@x.org>"), "\"Bot\" <bot@x.org>");
        assert_eq!(encode_address("Bé <bot@x.org>"), "=?UTF-8?B?QsOp?= <bot@x.org>");
    }

    #[test]
    fn built_reply_parses_back() {
        let mail = OutMail {
            from: "bot@example.com".into(),
            to: "alice@example.com".into(),
            subject: "Re: Xin chào thế giới, đây là một tiêu đề rất dài để kiểm tra".into(),
            body: "Line one\n.dot line é".into(),
            in_reply_to: Some("<m1@example.com>".into()),
            references: vec!["<m0@example.com>".into(), "<m1@example.com>".into()],
            attachments: vec![Attachment { name: "báo cáo.txt".into(), mime: "text/plain".into(), data: b"data".to_vec() }],
            auto_reply: false,
            message_id: "<x@example.com>".into(),
        };
        let raw = build(&mail);
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.lines().all(|l| l.len() <= 998));
        let p = parse(&raw);
        assert_eq!(p.header_text("Subject"), mail.subject);
        assert_eq!(p.header("In-Reply-To"), Some("<m1@example.com>"));
        assert_eq!(p.header("References"), Some("<m0@example.com> <m1@example.com>"));
        assert_eq!(p.header("MIME-Version"), Some("1.0"));
        assert_eq!(extract_text(&p), "Line one\n.dot line é");
        let atts = attachments(&p);
        assert_eq!(atts[0].filename().as_deref(), Some("báo cáo.txt"));
        assert_eq!(atts[0].decoded(), b"data");
    }
}
