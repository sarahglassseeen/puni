//! Signal through a running signal-cli daemon in HTTP mode
//! (`signal-cli -a +123 daemon --http host:port`), as nanobot does:
//! JSON-RPC on `POST /api/v1/rpc`, incoming messages as Server-Sent Events
//! on `GET /api/v1/events`.
//!
//! Policy (checked here, before core): DMs follow `dm.enabled` / `dm.policy`
//! / `dm.allowFrom` (plus pairing; unknown senders get a pairing code),
//! groups follow `group.enabled` / `group.policy` / `group.allowFrom` and
//! `group.requireMention`. The last `groupMessageBufferSize` messages of a
//! group are sent along as context when the bot is addressed. Markdown in
//! replies becomes Signal text styles.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use punibot_core::channels::text::split_message;
use punibot_core::channels::{async_trait, too_large, Channel, ChannelContext, ChannelFactory, Inbound, Outbound, SendError, Stop, Target};
use regex::{Captures, Regex};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::util::{self, backoff, unique_path};

const MAX_MESSAGE_LEN: usize = 64_000;
const TYPING_REFRESH: Duration = Duration::from_secs(10);
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ATTACHMENT_BYTES: usize = 100 * 1024 * 1024;

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "signal"
    }

    fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        let cfg = Settings::from_ctx(&ctx)?;
        let rpc = Rpc::new(&cfg.base);
        let mut aliases = HashSet::new();
        aliases.extend(normalize_id(&cfg.phone));
        Ok(Arc::new(Signal {
            ctx,
            cfg,
            rpc,
            aliases: Mutex::new(aliases),
            buffers: Mutex::new(HashMap::new()),
            typing: Mutex::new(HashMap::new()),
        }))
    }

    async fn verify(&self, ctx: &ChannelContext) -> Result<String, String> {
        let cfg = Settings::from_ctx(ctx)?;
        let rpc = Rpc::new(&cfg.base);
        rpc.check().await.map_err(|e| format!("{e}. Start it with: signal-cli -a {} daemon --http {}", cfg.phone, cfg.host_port))?;
        // Multi-account daemons list their accounts; ours must be one of them.
        if let Ok(Value::Array(list)) = rpc.call("listAccounts", Value::Null).await {
            let numbers: Vec<String> =
                list.iter().filter_map(|a| a.get("number").or(Some(a)).and_then(Value::as_str).map(str::to_string)).collect();
            if !numbers.is_empty() && !numbers.iter().any(|n| ids_match(n, &cfg.phone)) {
                return Err(format!("{} is not registered in this signal-cli (accounts: {})", cfg.phone, numbers.join(", ")));
            }
        }
        if let Ok(Value::Array(st)) = rpc.call("getUserStatus", json!({ "recipient": [cfg.phone] })).await {
            if st.iter().any(|s| s.get("isRegistered") == Some(&Value::Bool(false))) {
                return Err(format!("{} is not registered with Signal", cfg.phone));
            }
        }
        let version = match rpc.call("version", Value::Null).await {
            Ok(v) => v.get("version").and_then(Value::as_str).map(|v| format!(" (signal-cli {v})")).unwrap_or_default(),
            Err(e) => return Err(format!("signal-cli does not answer: {e}")),
        };
        Ok(format!("Signal {}{version}", cfg.phone))
    }
}

// ---------------------------------------------------------------------------
// Settings and policy

#[derive(Debug, Clone)]
struct Settings {
    phone: String,
    base: String,
    host_port: String,
    dm_enabled: bool,
    dm_open: bool,
    dm_allow: Vec<String>,
    group_enabled: bool,
    group_open: bool,
    group_allow: Vec<String>,
    require_mention: bool,
    buffer_size: usize,
    attachments_dir: PathBuf,
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default()
}

impl Settings {
    fn from_ctx(ctx: &ChannelContext) -> Result<Self, String> {
        let phone = ctx.str("phoneNumber");
        if phone.is_empty() {
            return Err("Signal needs phoneNumber (the account signal-cli runs with -a).".into());
        }
        let host = ctx.str_or("daemonHost", "localhost");
        let port = ctx.int("daemonPort", 8080);
        let host_port = format!("{host}:{port}");
        let dir = ctx.str("attachmentsDir");
        let attachments_dir = match dir.strip_prefix('~') {
            _ if dir.is_empty() => home().join(".local").join("share").join("signal-cli").join("attachments"),
            Some(rest) => home().join(rest.trim_start_matches(['/', '\\'])),
            None => PathBuf::from(&dir),
        };
        Ok(Self {
            base: format!("http://{host_port}"),
            host_port,
            phone,
            dm_enabled: ctx.bool("dm.enabled", true),
            dm_open: ctx.str_or("dm.policy", "allowlist") == "open",
            dm_allow: ctx.list("dm.allowFrom"),
            group_enabled: ctx.bool("group.enabled", false),
            group_open: ctx.str_or("group.policy", "allowlist") == "open",
            group_allow: ctx.list("group.allowFrom"),
            require_mention: ctx.bool("group.requireMention", true),
            buffer_size: ctx.int("groupMessageBufferSize", 20).max(1) as usize,
            attachments_dir,
        })
    }

    /// Whether the bot answers a group message (`text` as received, with
    /// `mentions` from signal-cli; `aliases` are the bot's own ids).
    fn should_respond_in_group(&self, text: &str, mentions: &[Value], aliases: &HashSet<String>) -> bool {
        if !self.require_mention {
            return true;
        }
        if mentions.iter().any(|m| mention_ids(m).iter().any(|id| matches_alias(id, aliases))) {
            return true;
        }
        // Some clients send mention spans without ids: a leading one counts.
        for m in mentions.iter().filter(|m| mention_ids(m).is_empty()) {
            if let Some((start, _)) = mention_span(text, m) {
                if text[..start].trim().is_empty() {
                    return true;
                }
            }
        }
        if mentions.is_empty() && leading_placeholder(text).is_some() {
            return true;
        }
        !text.is_empty() && normalize_id(&self.phone).iter().any(|id| text.contains(id.as_str()))
    }
}

/// Phone/UUID variants used for matching: as given, lowercase, with and
/// without the leading `+`.
fn normalize_id(value: &str) -> Vec<String> {
    let raw = value.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let mut out = vec![raw.to_string()];
    let lower = raw.to_lowercase();
    if lower != raw {
        out.push(lower);
    }
    if let Some(rest) = raw.strip_prefix('+').filter(|r| !r.is_empty()) {
        out.push(rest.to_string());
    } else if raw.chars().all(|c| c.is_ascii_digit()) {
        out.push(format!("+{raw}"));
    }
    out
}

fn variants(composite: &str) -> HashSet<String> {
    composite.split('|').flat_map(normalize_id).collect()
}

fn ids_match(a: &str, b: &str) -> bool {
    !variants(a).is_disjoint(&variants(b))
}

fn matches_alias(id: &str, aliases: &HashSet<String>) -> bool {
    normalize_id(id).iter().any(|v| aliases.contains(v))
}

/// `sender` (`+123|uuid`) against an allowlist whose entries may be single
/// ids or composites; `*` allows everyone.
fn matches_allowlist(sender: &str, allow: &[String]) -> bool {
    allow.iter().any(|a| a == "*") || own_entry(sender, allow).is_some()
}

/// The entry of an allowlist that is the sender's own.
fn own_entry(sender: &str, allow: &[String]) -> Option<String> {
    let s = variants(sender);
    allow.iter().find(|a| a.as_str() != "*" && !variants(a).is_disjoint(&s)).cloned()
}

/// Every sender id the envelope carries (phone, UUID, service id).
fn sender_parts(env: &Value) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for key in ["sourceNumber", "source", "sourceUuid", "sourceServiceId", "sourceAci", "sourceACI"] {
        if let Some(v) = env.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
            if !parts.iter().any(|p| p == v) {
                parts.push(v.to_string());
            }
        }
    }
    parts
}

/// The id replies go to: a phone number when there is one.
fn primary_sender(parts: &[String]) -> String {
    parts
        .iter()
        .find(|p| p.starts_with('+') || (!p.is_empty() && p.chars().all(|c| c.is_ascii_digit())))
        .or(parts.first())
        .cloned()
        .unwrap_or_default()
}

fn extract_group_id(data: &Value) -> Option<String> {
    ["groupInfo", "groupV2"].iter().filter_map(|k| data.get(*k)).find_map(|g| {
        ["groupId", "id", "groupID"].iter().find_map(|k| g.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
    })
}

/// Ids in a mention (`number`, `uuid`, `serviceId`, `aci`, nested up to two levels).
fn mention_ids(m: &Value) -> Vec<String> {
    fn walk(v: &Value, depth: usize, out: &mut Vec<String>) {
        let Some(obj) = v.as_object() else { return };
        if depth > 2 {
            return;
        }
        for (k, child) in obj {
            let k = k.to_lowercase();
            match child {
                Value::String(s) if !s.is_empty() && !out.contains(s) && ["number", "uuid", "serviceid", "aci"].iter().any(|t| k.contains(t)) => {
                    out.push(s.clone());
                }
                Value::Object(_) => walk(child, depth + 1, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(m, 0, &mut out);
    out
}

/// Byte index of a UTF-16 offset (Signal ranges count UTF-16 units).
fn utf16_to_byte(s: &str, units: usize) -> Option<usize> {
    let mut u = 0;
    for (i, c) in s.char_indices() {
        if u >= units {
            return (u == units).then_some(i);
        }
        u += c.len_utf16();
    }
    (u == units).then_some(s.len())
}

/// A mention's byte range in `text`.
fn mention_span(text: &str, m: &Value) -> Option<(usize, usize)> {
    let start = m.get("start").and_then(Value::as_i64).unwrap_or(0);
    let len = m.get("length").and_then(Value::as_i64).unwrap_or(0);
    if start < 0 || len <= 0 {
        return None;
    }
    let s = utf16_to_byte(text, start as usize)?;
    let e = utf16_to_byte(text, (start + len) as usize).unwrap_or(text.len());
    (e > s).then_some((s, e))
}

/// A leading mention placeholder (U+FFFC) when the mention list is missing.
fn leading_placeholder(text: &str) -> Option<(usize, usize)> {
    let (i, c) = text.char_indices().find(|(_, c)| !c.is_whitespace())?;
    if !matches!(c, '\u{fffc}' | '\u{fffd}' | '\u{1b}') {
        return None;
    }
    let end = i + c.len_utf8();
    text[end..].chars().next().is_none_or(char::is_whitespace).then_some((i, end))
}

/// Remove the bot's own mentions from a group message.
fn strip_bot_mention(text: &str, mentions: &[Value], aliases: &HashSet<String>) -> String {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for m in mentions {
        let Some(span) = mention_span(text, m) else { continue };
        let ids = mention_ids(m);
        if ids.iter().any(|id| matches_alias(id, aliases)) || (ids.is_empty() && text[..span.0].trim().is_empty()) {
            spans.push(span);
        }
    }
    if spans.is_empty() {
        spans.extend(leading_placeholder(text));
    }
    spans.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = text.to_string();
    for (s, e) in spans {
        if e <= out.len() && out.is_char_boundary(s) && out.is_char_boundary(e) {
            out.replace_range(s..e, "");
        }
    }
    out.trim().to_string()
}

/// Base64 group ids contain `=` or are long without dashes (UUIDs have them).
fn is_group_chat_id(chat_id: &str) -> bool {
    chat_id.contains('=') || (chat_id.chars().count() > 40 && !chat_id.contains('-'))
}

fn is_group_target(t: &Target) -> bool {
    t.meta.get("group").and_then(Value::as_bool).unwrap_or_else(|| is_group_chat_id(&t.chat_id))
}

// ---------------------------------------------------------------------------
// Markdown → Signal text styles

#[derive(Clone)]
struct Run {
    text: String,
    styles: BTreeSet<&'static str>,
    opaque: bool,
}

impl Run {
    fn new(text: impl Into<String>, styles: &BTreeSet<&'static str>) -> Self {
        Run { text: text.into(), styles: styles.clone(), opaque: false }
    }
    fn styled(text: impl Into<String>, styles: &BTreeSet<&'static str>, add: &'static str, opaque: bool) -> Self {
        let mut s = styles.clone();
        s.insert(add);
        Run { text: text.into(), styles: s, opaque }
    }
}

struct Patterns {
    code_block: Regex,
    inline_code: Regex,
    header: Regex,
    quote: Regex,
    bullet: Regex,
    olist: Regex,
    link: Regex,
    bold: Regex,
    italic: Regex,
    strike: Regex,
    token: Regex,
    table_row: Regex,
    table_sep: Regex,
    cell_strip: [Regex; 4],
    url_prefix: Regex,
}

fn patterns() -> &'static Patterns {
    static P: std::sync::OnceLock<Patterns> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let r = |s: &str| Regex::new(s).expect("static regex");
        Patterns {
            code_block: r(r"```(?:[^`\n]*\n)?([\s\S]*?)```"),
            inline_code: r(r"`([^`\n]+)`"),
            header: r(r"(?m)^#{1,6}\s+(.+)$"),
            quote: r(r"(?m)^>\s*(.*)$"),
            bullet: r(r"(?m)^[-*]\s+"),
            olist: r(r"(?m)^(\d+)\.\s+"),
            link: r(r"\[([^\]]+)\]\(([^)]+)\)"),
            bold: r(r"(?s)\*\*(.+?)\*\*|__(.+?)__"),
            italic: r(r"\*([^*\n]+)\*|_([^_\n]+)_"),
            strike: r(r"(?s)~~(.+?)~~|~([^~\n]+)~"),
            token: r("\x00C(\\d+)\x00"),
            table_row: r(r"^\s*\|.+\|"),
            table_sep: r(r"^:?-+:?$"),
            cell_strip: [r(r"\*\*(.+?)\*\*"), r(r"__(.+?)__"), r(r"~~(.+?)~~"), r(r"`([^`]+)`")],
            url_prefix: r(r"^https?://(www\.)?"),
        }
    })
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Split every non-opaque run at the matches of `re`. `guard` stands in for
/// the look-around assertions of nanobot's Python patterns.
type Guard<'a> = Option<&'a dyn Fn(&str, &Captures) -> bool>;
type Make<'a> = &'a dyn Fn(&Captures, &BTreeSet<&'static str>) -> Vec<Run>;

fn transform(runs: Vec<Run>, re: &Regex, guard: Guard, make: Make) -> Vec<Run> {
    let mut out = Vec::new();
    for run in runs {
        if run.opaque {
            out.push(run);
            continue;
        }
        let t = run.text.as_str();
        let (mut pos, mut from) = (0, 0);
        while from <= t.len() {
            let Some(c) = re.captures_at(t, from) else { break };
            let Some(m) = c.get(0) else { break };
            let next = m.start() + t[m.start()..].chars().next().map_or(1, char::len_utf8);
            if guard.is_some_and(|g| !g(t, &c)) {
                from = next;
                continue;
            }
            if m.start() > pos {
                out.push(Run::new(&t[pos..m.start()], &run.styles));
            }
            out.extend(make(&c, &run.styles));
            pos = m.end();
            from = if m.end() > m.start() { m.end() } else { next };
        }
        if pos < t.len() {
            out.push(Run::new(&t[pos..], &run.styles));
        }
    }
    out
}

fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let u = c as u32;
            let wide = matches!(u, 0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
                | 0xFE30..=0xFE4F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD);
            if wide { 2 } else { 1 }
        })
        .sum()
}

/// A Markdown table as aligned plain text (unchanged when it is not one).
fn render_table(lines: &[&str]) -> String {
    let p = patterns();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut has_sep = false;
    for line in lines {
        let cells: Vec<String> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|c| p.cell_strip.iter().fold(c.to_string(), |acc, re| re.replace_all(&acc, "$1").into_owned()).trim().to_string())
            .collect();
        if cells.iter().filter(|c| !c.is_empty()).all(|c| p.table_sep.is_match(c)) {
            has_sep = true;
            continue;
        }
        rows.push(cells);
    }
    if rows.is_empty() || !has_sep {
        return lines.join("\n");
    }
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
    for r in rows.iter_mut() {
        r.resize(ncols, String::new());
    }
    let widths: Vec<usize> = (0..ncols).map(|c| rows.iter().map(|r| display_width(&r[c])).max().unwrap_or(0)).collect();
    let row = |cells: &[String]| {
        cells.iter().zip(&widths).map(|(c, w)| format!("{c}{}", " ".repeat(w.saturating_sub(display_width(c))))).collect::<Vec<_>>().join("  ")
    };
    let mut out = vec![row(&rows[0])];
    out.push(widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("  "));
    out.extend(rows[1..].iter().map(|r| row(r)));
    out.join("\n")
}

/// Markdown to plain text plus signal-cli `textStyle` entries
/// (`start:length:STYLE`, in UTF-16 units).
fn markdown_to_signal(text: &str) -> (String, Vec<String>) {
    if text.is_empty() {
        return (String::new(), Vec::new());
    }
    let p = patterns();
    let mut protected: Vec<String> = Vec::new();
    let text = p
        .code_block
        .replace_all(text, |c: &Captures| {
            protected.push(c.get(1).map_or("", |m| m.as_str()).to_string());
            format!("\x00C{}\x00", protected.len() - 1)
        })
        .into_owned();

    let lines: Vec<&str> = text.split('\n').collect();
    let mut rebuilt: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if p.table_row.is_match(lines[i]) {
            let start = i;
            while i < lines.len() && p.table_row.is_match(lines[i]) {
                i += 1;
            }
            let tbl = &lines[start..i];
            let rendered = render_table(tbl);
            if rendered != tbl.join("\n") {
                protected.push(rendered);
                rebuilt.push(format!("\x00C{}\x00", protected.len() - 1));
            } else {
                rebuilt.extend(tbl.iter().map(|l| l.to_string()));
            }
        } else {
            rebuilt.push(lines[i].to_string());
            i += 1;
        }
    }
    let none = BTreeSet::new();
    let mut runs = vec![Run::new(rebuilt.join("\n"), &none)];
    let g = |c: &Captures, i: usize| c.get(i).map_or("", |m| m.as_str()).to_string();

    runs = transform(runs, &p.token, None, &|c, s| {
        match c.get(1).and_then(|m| m.as_str().parse::<usize>().ok()).and_then(|i| protected.get(i)) {
            Some(t) => vec![Run::styled(t.clone(), s, "MONOSPACE", true)],
            None => vec![Run::new(g(c, 0), s)],
        }
    });
    runs = transform(runs, &p.inline_code, None, &|c, s| vec![Run::styled(g(c, 1), s, "MONOSPACE", true)]);
    runs = transform(runs, &p.header, None, &|c, s| vec![Run::styled(g(c, 1), s, "BOLD", false)]);
    runs = transform(runs, &p.quote, None, &|c, s| vec![Run::new(g(c, 1), s)]);
    runs = transform(runs, &p.bullet, None, &|_, s| vec![Run::new("• ", s)]);
    runs = transform(runs, &p.olist, None, &|c, s| vec![Run::new(format!("{}. ", g(c, 1)), s)]);
    runs = transform(runs, &p.link, None, &|c, s| {
        let (label, url) = (g(c, 1), g(c, 2));
        let norm = |u: &str| p.url_prefix.replace(u, "").trim_end_matches('/').to_lowercase();
        if norm(&url) == norm(&label) { vec![Run::new(url, s)] } else { vec![Run::new(format!("{label} ({url})"), s)] }
    });
    runs = transform(runs, &p.bold, None, &|c, s| {
        let inner = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
        vec![Run::styled(inner, s, "BOLD", false)]
    });
    let before = |t: &str, i: usize| t[..i].chars().next_back();
    let after = |t: &str, i: usize| t[i..].chars().next();
    let italic_guard = |t: &str, c: &Captures| {
        let Some(m) = c.get(0) else { return false };
        let (b, a) = (before(t, m.start()), after(t, m.end()));
        if c.get(1).is_some() {
            b != Some('*') && a != Some('*')
        } else {
            let alnum = |x: Option<char>| x.is_some_and(|x| x.is_ascii_alphanumeric() || x == '_');
            !alnum(b) && !alnum(a)
        }
    };
    runs = transform(runs, &p.italic, Some(&italic_guard), &|c, s| {
        vec![Run::styled(c.get(1).or(c.get(2)).map_or("", |m| m.as_str()), s, "ITALIC", false)]
    });
    let strike_guard = |t: &str, c: &Captures| {
        let Some(m) = c.get(0) else { return false };
        let bad = |x: Option<char>| x.is_some_and(|x| x == '~' || is_word(x));
        c.get(1).is_some() || (!bad(before(t, m.start())) && !bad(after(t, m.end())))
    };
    runs = transform(runs, &p.strike, Some(&strike_guard), &|c, s| {
        vec![Run::styled(c.get(1).or(c.get(2)).map_or("", |m| m.as_str()), s, "STRIKETHROUGH", false)]
    });

    let mut plain = String::new();
    let mut styles = Vec::new();
    let mut offset = 0;
    for run in runs.iter().filter(|r| !r.text.is_empty()) {
        plain.push_str(&run.text);
        let len = run.text.encode_utf16().count();
        for st in &run.styles {
            styles.push(format!("{offset}:{len}:{st}"));
        }
        offset += len;
    }
    (plain, styles)
}

/// Spread style ranges over the pieces `plain` was split into, rebased to
/// each piece.
fn partition_styles(plain: &str, chunks: &[String], styles: &[String]) -> Vec<Vec<String>> {
    let mut ranges = Vec::new();
    let mut cursor = 0;
    for chunk in chunks {
        let start = plain.get(cursor..).and_then(|rest| rest.find(chunk.as_str())).map_or(cursor, |i| cursor + i);
        let u_start = plain.get(..start).map_or(0, |s| s.encode_utf16().count());
        ranges.push((u_start, u_start + chunk.encode_utf16().count()));
        cursor = (start + chunk.len()).min(plain.len());
        while !plain.is_char_boundary(cursor) {
            cursor -= 1;
        }
    }
    let mut out = vec![Vec::new(); chunks.len()];
    for entry in styles {
        let mut it = entry.splitn(3, ':');
        let (Some(Ok(s)), Some(Ok(l)), Some(style)) = (it.next().map(str::parse::<usize>), it.next().map(str::parse::<usize>), it.next()) else {
            continue;
        };
        for (i, (cs, ce)) in ranges.iter().enumerate() {
            let (a, b) = (s.max(*cs), (s + l).min(*ce));
            if b > a {
                out[i].push(format!("{}:{}:{style}", a - cs, b - a));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// JSON-RPC client

#[derive(Clone)]
struct Rpc {
    http: reqwest::Client,
    base: String,
    next_id: Arc<AtomicU64>,
}

impl Rpc {
    fn new(base: &str) -> Self {
        // No overall timeout: the event stream stays open. No connection is used
        // twice: one the daemon closes at that moment would look like a message
        // that it has got and never answered.
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).pool_max_idle_per_host(0).no_proxy().build().unwrap_or_default();
        Rpc { http, base: base.to_string(), next_id: Arc::new(AtomicU64::new(1)) }
    }

    async fn check(&self) -> Result<(), String> {
        let resp = self.http.get(format!("{}/api/v1/check", self.base)).timeout(Duration::from_secs(10)).send().await;
        match resp {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => Err(format!("signal-cli daemon check returned HTTP {}", r.status().as_u16())),
            Err(e) => Err(format!("signal-cli daemon not responding at {}: {e}", self.base)),
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, SendError> {
        self.call_within(RPC_TIMEOUT, method, params).await
    }

    async fn call_within(&self, time: Duration, method: &str, params: Value) -> Result<Value, SendError> {
        // Once the daemon is reached a message counts as handed over: it goes on
        // with it, whether anybody still waits for the answer or not.
        let lost = |e: reqwest::Error| match method {
            "send" if !e.is_connect() => util::unknown("signal-cli"),
            _ => SendError::retry(format!("signal-cli {method}: {e}")),
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut req = json!({ "jsonrpc": "2.0", "method": method, "id": id });
        if !params.is_null() {
            req["params"] = params;
        }
        let resp = self.http.post(format!("{}/api/v1/rpc", self.base)).timeout(time).json(&req).send().await.map_err(lost)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(SendError::from_status(status, format!("signal-cli {method}: HTTP {status}")));
        }
        let body: Value = resp.json().await.map_err(lost)?;
        if let Some(err) = body.get("error").filter(|e| !e.is_null()) {
            let msg = err.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| err.to_string());
            let lower = msg.to_lowercase();
            let e = format!("signal-cli {method}: {msg}");
            return Err(if lower.contains("rate limit") || lower.contains("timeout") { SendError::retry(e) } else { SendError::fatal(e) });
        }
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    }

    /// `sendTyping`, trying the parameter shapes different signal-cli
    /// versions accept.
    async fn typing(&self, chat_id: &str, group: bool) {
        let key = if group { "groupId" } else { "recipient" };
        for p in [json!({ key: chat_id }), json!({ key: [chat_id] })] {
            if self.call("sendTyping", p).await.is_ok() {
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Driver

struct Buffered {
    sender: String,
    text: String,
}

pub struct Signal {
    ctx: ChannelContext,
    cfg: Settings,
    rpc: Rpc,
    /// The bot account's ids (phone variants, UUID once known).
    aliases: Mutex<HashSet<String>>,
    buffers: Mutex<HashMap<String, VecDeque<Buffered>>>,
    typing: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl Signal {
    fn remember_aliases<'a>(&self, ids: impl IntoIterator<Item = &'a String>) {
        let mut a = self.aliases.lock().unwrap();
        for id in ids {
            a.extend(normalize_id(id));
        }
    }

    /// One connection: check, open the event stream, handle events until it
    /// ends. Returns why it ended.
    async fn connect_once(self: &Arc<Self>, attempt: &mut u32) -> String {
        if let Err(e) = self.rpc.check().await {
            return e;
        }
        if let Err(e) = self.rpc.call("updateConfiguration", json!({ "typingIndicators": true })).await {
            if e.retryable {
                return e.message;
            }
            eprintln!("signal: cannot enable typing indicators: {e}");
        }
        // Learn the account's UUID so mentions by UUID are recognised.
        if let Ok(Value::Array(st)) = self.rpc.call("getUserStatus", json!({ "recipient": [self.cfg.phone] })).await {
            let ids: Vec<String> = st.iter().filter_map(|s| s.get("uuid").and_then(Value::as_str)).map(str::to_string).collect();
            self.remember_aliases(&ids);
        }
        let resp = match self.rpc.http.get(format!("{}/api/v1/events", self.rpc.base)).header("Accept", "text/event-stream").send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => return format!("Signal event stream failed: HTTP {}", r.status().as_u16()),
            Err(e) => return format!("Signal event stream failed: {e}"),
        };
        self.ctx.set_connected(Some(format!("Signal {}", self.cfg.phone)));
        *attempt = 0;
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut data: Vec<String> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => return format!("Signal event stream error: {e}"),
            };
            buf.extend_from_slice(&chunk);
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=nl).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() || line == ":" {
                    if !data.is_empty() {
                        let raw = std::mem::take(&mut data).join("\n");
                        match serde_json::from_str::<Value>(&raw) {
                            Ok(v) if v.is_object() => self.handle_event(&v).await,
                            _ => eprintln!("signal: ignoring bad event: {}", raw.chars().take(200).collect::<String>()),
                        }
                    }
                } else if let Some(d) = line.strip_prefix("data:") {
                    data.push(d.strip_prefix(' ').unwrap_or(d).to_string());
                }
            }
        }
        "Signal event stream closed".into()
    }

    async fn handle_event(self: &Arc<Self>, ev: &Value) {
        // Plain receive params, or a JSON-RPC notification wrapping them.
        let params = if ev.get("envelope").is_some() { ev } else { ev.get("params").unwrap_or(ev) };
        let Some(env) = params.get("envelope").filter(|e| e.is_object()) else { return };
        let parts = sender_parts(env);
        if parts.is_empty() {
            return;
        }
        let aliases = self.aliases.lock().unwrap().clone();
        if parts.iter().any(|p| matches_alias(p, &aliases)) {
            self.remember_aliases(&parts);
        }
        if env.get("receiptMessage").is_some_and(|r| !r.is_null()) {
            return;
        }
        let Some(dm) = env.get("dataMessage").filter(|d| d.is_object()) else { return };
        let name = env.get("sourceName").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        self.handle_data_message(&parts, dm, name).await;
    }

    async fn handle_data_message(self: &Arc<Self>, parts: &[String], data: &Value, name: Option<String>) {
        let text = data.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        let attachments: Vec<Value> = data.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
        let attachments: Vec<Value> = attachments.into_iter().filter(Value::is_object).collect();
        let mentions: Vec<Value> = data.get("mentions").and_then(Value::as_array).cloned().unwrap_or_default();
        let mentions: Vec<Value> = mentions.into_iter().filter(Value::is_object).collect();
        if data.get("reaction").is_some_and(|r| !r.is_null()) || (text.is_empty() && attachments.is_empty()) {
            return;
        }
        let sender_id = parts.join("|");
        let number = primary_sender(parts);
        let display = name.clone().unwrap_or_else(|| number.clone());
        let is_group = data.get("groupInfo").is_some_and(|g| !g.is_null()) || data.get("groupV2").is_some_and(|g| !g.is_null());
        let channel: Arc<dyn Channel> = self.clone();

        let (chat_id, content, own) = if is_group {
            let chat_id = extract_group_id(data).unwrap_or_else(|| number.clone());
            if !self.cfg.group_enabled || (!self.cfg.group_open && !matches_group(&chat_id, &self.cfg.group_allow)) {
                return;
            }
            let context = self.buffer_and_context(&chat_id, &display, &text);
            let aliases = self.aliases.lock().unwrap().clone();
            let is_command = text.trim().starts_with('/');
            if !is_command && !self.cfg.should_respond_in_group(&text, &mentions, &aliases) {
                return;
            }
            let body = strip_bot_mention(&text, &mentions, &aliases);
            // Who writes core puts in front of it all, so what the others have
            // written is told apart from his own words. Commands stay bare, so
            // that core recognises them.
            let mut content = String::new();
            if !is_command && !context.is_empty() {
                content = format!("[Recent group messages for context:]\n{context}\n---\nCurrent message:\n");
            }
            content.push_str(&body);
            (chat_id, content, None)
        } else {
            if !self.cfg.dm_enabled {
                return;
            }
            // What lets him in as a person, not as one of everybody.
            let own = own_entry(&sender_id, &self.cfg.dm_allow)
                .or_else(|| parts.iter().flat_map(|p| normalize_id(p)).find(|v| punibot_core::pairing::is_approved(&self.ctx.name, v)));
            if !self.cfg.dm_open && !matches_allowlist(&sender_id, &self.cfg.dm_allow) && own.is_none() {
                // Core answers with a pairing code.
                let msg = Inbound { sender_id: number.clone(), sender_name: name, chat_id: number, is_dm: true, ..Default::default() };
                self.ctx.receive(channel, msg).await;
                return;
            }
            (number.clone(), text.clone(), own)
        };

        let mut content = content;
        let mut media = Vec::new();
        for a in &attachments {
            match self.fetch_attachment(a, &chat_id, is_group).await {
                Ok(p) => media.push(p),
                Err(e) => {
                    let fname = a.get("filename").and_then(Value::as_str).unwrap_or("file");
                    eprintln!("signal: attachment {fname}: {e}");
                    content.push_str(&format!("\n[attachment: {fname} - {e}]"));
                }
            }
        }
        let msg = Inbound {
            sender_id: number,
            sender_name: name,
            chat_id,
            text: content.trim().to_string(),
            media,
            is_dm: !is_group,
            meta: json!({ "group": is_group, "timestamp": data.get("timestamp") }),
            // The DM/group policy above already allowed this sender.
            authorized: Some(true),
            authorization_id: own,
            ..Default::default()
        };
        self.ctx.receive(channel, msg).await;
    }

    /// Add a group message to the buffer; returns the earlier messages as
    /// context lines.
    fn buffer_and_context(&self, group: &str, sender: &str, text: &str) -> String {
        let mut buffers = self.buffers.lock().unwrap();
        let buf = buffers.entry(group.to_string()).or_default();
        let lines: Vec<String> = buf.iter().map(|m| format!("{}: {}", m.sender, m.text.chars().take(200).collect::<String>())).collect();
        buf.push_back(Buffered { sender: sender.to_string(), text: text.to_string() });
        while buf.len() > self.cfg.buffer_size {
            buf.pop_front();
        }
        let keep = self.cfg.buffer_size.saturating_sub(1);
        lines[lines.len().saturating_sub(keep)..].join("\n")
    }

    /// Copy an attachment from signal-cli's attachment folder, or ask the
    /// daemon for it (`getAttachment`).
    async fn fetch_attachment(&self, a: &Value, chat_id: &str, is_group: bool) -> Result<PathBuf, String> {
        let id = a.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("no id")?;
        let fname = a.get("filename").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| {
            let ext = a.get("contentType").and_then(Value::as_str).and_then(|t| t.split('/').nth(1)).unwrap_or("bin");
            format!("attachment_{id}.{}", ext.split(';').next().unwrap_or("bin"))
        });
        let dest = unique_path(&self.ctx.media_dir(), &format!("signal_{fname}"));
        let src = self.cfg.attachments_dir.join(id);
        if !id.contains(['/', '\\']) && src.is_file() {
            std::fs::copy(&src, &dest).map_err(|e| e.to_string())?;
            return Ok(dest);
        }
        let key = if is_group { "groupId" } else { "recipient" };
        let res = self.rpc.call("getAttachment", json!({ "id": id, key: chat_id })).await.map_err(|_| "not found".to_string())?;
        let b64 = res.as_str().or_else(|| res.get("data").and_then(Value::as_str)).ok_or("not found")?;
        if b64.len() / 4 * 3 > MAX_ATTACHMENT_BYTES {
            return Err("too large".into());
        }
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).map_err(|_| "bad data".to_string())?;
        std::fs::write(&dest, bytes).map_err(|e| e.to_string())?;
        Ok(dest)
    }

    fn stop_typing(&self, chat_id: &str) {
        if let Some(h) = self.typing.lock().unwrap().remove(chat_id) {
            h.abort();
        }
    }
}

/// The size of a file that Signal takes, or why it does not.
fn sendable(path: &Path) -> Result<u64, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err("it is not a file".into());
    }
    if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
        return Err(too_large(MAX_ATTACHMENT_BYTES as u64, "Signal"));
    }
    Ok(meta.len())
}

fn matches_group(group: &str, allow: &[String]) -> bool {
    allow.iter().any(|a| a == "*" || a == group)
}

#[async_trait]
impl Channel for Signal {
    async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
        let mut attempt = 0u32;
        loop {
            let err = tokio::select! {
                e = self.connect_once(&mut attempt) => e,
                _ = stop.wait() => break,
            };
            eprintln!("signal: {err}");
            self.ctx.set_reconnecting(&err);
            if !stop.sleep(backoff(attempt).min(Duration::from_secs(30))).await {
                break;
            }
            attempt += 1;
        }
        for (_, h) in self.typing.lock().unwrap().drain() {
            h.abort();
        }
        Ok(())
    }

    async fn send(&self, msg: &Outbound) -> Result<(), SendError> {
        let mut text = msg.text.clone();
        for row in &msg.buttons {
            text.push_str(&format!("\n{}", row.iter().map(|b| format!("[{b}]")).collect::<Vec<_>>().join(" ")));
        }
        let (plain, styles) = markdown_to_signal(&text);
        let mut parts = util::Parts::new();
        let (mut files, mut bytes) = (Vec::new(), 0);
        for p in &msg.media {
            match sendable(p) {
                Ok(n) => {
                    files.push(p.to_string_lossy().to_string());
                    bytes += n;
                }
                Err(why) => parts.leave_out(p, why),
            }
        }
        if plain.trim().is_empty() && files.is_empty() {
            return parts.end();
        }
        let group = is_group_target(&msg.target);
        let chunks = if plain.trim().is_empty() { vec![String::new()] } else { split_message(&plain, MAX_MESSAGE_LEN, false) };
        let chunk_styles = partition_styles(&plain, &chunks, &styles);
        for (i, chunk) in chunks.iter().enumerate() {
            let mut params = json!({ "message": chunk });
            if group {
                params["groupId"] = json!(msg.target.chat_id);
            } else {
                params["recipient"] = json!([msg.target.chat_id]);
            }
            if let Some(st) = chunk_styles.get(i).filter(|s| !s.is_empty()) {
                params["textStyle"] = json!(st);
            }
            // The daemon answers once all of it is on its way, files included.
            let mut time = util::time_for(0);
            if i == 0 && !files.is_empty() {
                params["attachments"] = json!(files);
                time = util::time_for(bytes);
            }
            while parts.piece(chunk, self.rpc.call_within(time, "send", params.clone()).await.map(|_| ())).await? {}
        }
        parts.end()
    }

    async fn turn_started(&self, target: &Target) {
        let (rpc, chat, group) = (self.rpc.clone(), target.chat_id.clone(), is_group_target(target));
        let h = tokio::spawn(async move {
            loop {
                rpc.typing(&chat, group).await;
                tokio::time::sleep(TYPING_REFRESH).await;
            }
        });
        if let Some(old) = self.typing.lock().unwrap().insert(target.chat_id.clone(), h) {
            old.abort();
        }
    }

    async fn turn_finished(&self, target: &Target) {
        // No explicit stop: the indicator expires on its own, which reads
        // better than an instant start/stop for quick answers.
        self.stop_typing(&target.chat_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            phone: "+15550001".into(),
            base: String::new(),
            host_port: String::new(),
            dm_enabled: true,
            dm_open: false,
            dm_allow: vec![],
            group_enabled: true,
            group_open: true,
            group_allow: vec![],
            require_mention: true,
            buffer_size: 3,
            attachments_dir: PathBuf::new(),
        }
    }

    fn aliases() -> HashSet<String> {
        variants("+15550001|abcd-uuid")
    }

    /// signal-cli has got a message with a file and is still uploading it: it is
    /// not handed over again. (Here it hangs up instead of letting us wait.)
    #[tokio::test]
    async fn what_was_handed_over_is_not_sent_again() {
        use punibot_core::channels::{send_with_retry, OutKind};
        use tokio::io::AsyncReadExt;
        punibot_core::island::set_lang("en");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = Arc::new(AtomicU64::new(0));
        let count = taken.clone();
        let daemon = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (mut got, mut tmp) = (String::new(), [0u8; 4096]);
                while !got.contains("\"method\":\"send\"") {
                    match sock.read(&mut tmp).await {
                        Ok(n) if n > 0 => got.push_str(&String::from_utf8_lossy(&tmp[..n])),
                        _ => break,
                    }
                }
                count.fetch_add(1, Ordering::SeqCst);
            }
        });
        let root = std::env::temp_dir().join(format!("signal-slow-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = punibot_core::config::Config::default();
        let state = punibot_core::state::AppState::new(cfg.clone(), punibot_core::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let section = json!({ "phoneNumber": "+15550001", "daemonHost": "127.0.0.1", "daemonPort": port });
        let signal = Factory.create(ChannelContext::new(state, "signal", section.as_object().unwrap().clone(), &cfg)).unwrap();
        let video = root.join("video.mp4");
        std::fs::write(&video, "x").unwrap();
        let mut msg = Outbound::text(Target::new("+15550002"), "", OutKind::Answer);
        msg.media = vec![video];
        let e = send_with_retry(&cfg, signal.as_ref(), &msg).await.unwrap_err();
        assert!(!e.retryable && e.message.contains("not known whether it arrived"), "{e}");
        assert_eq!(taken.load(Ordering::SeqCst), 1);
        // Files that Signal does not take, and no words: nothing is handed over.
        let big = root.join("big.mp4");
        std::fs::File::create(&big).unwrap().set_len(101 << 20).unwrap();
        msg.media = vec![big, root.join("gone.mp4")];
        let e = signal.send(&msg).await.unwrap_err();
        assert!(e.message.starts_with("Nothing was sent: big.mp4 (larger than 100 MB, the most Signal takes), gone.mp4 ("), "{e}");
        assert_eq!(taken.load(Ordering::SeqCst), 1);
        // The daemon does not run: that can be tried again.
        daemon.abort();
        let _ = daemon.await;
        msg.media.clear();
        msg.text = "hi".into();
        assert!(signal.send(&msg).await.unwrap_err().retryable);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ids_and_allowlist() {
        assert_eq!(normalize_id(" +123 "), vec!["+123", "123"]);
        assert_eq!(normalize_id("123"), vec!["123", "+123"]);
        assert_eq!(normalize_id("ABC"), vec!["ABC", "abc"]);
        assert!(matches_allowlist("+123|uuid-x", &["123".into()]));
        assert!(matches_allowlist("+123|UUID-X", &["uuid-x".into()]));
        assert!(matches_allowlist("+9", &["*".into()]));
        assert!(!matches_allowlist("+9", &["+8|uuid".into()]));
        assert!(!matches_allowlist("+9", &[]));
        let env = json!({ "source": "+1", "sourceNumber": "+1", "sourceUuid": "u-1" });
        let parts = sender_parts(&env);
        assert_eq!(parts, vec!["+1", "u-1"]);
        assert_eq!(primary_sender(&["u-1".into(), "+1".into()]), "+1");
        assert_eq!(extract_group_id(&json!({ "groupInfo": { "groupId": "g==" } })).as_deref(), Some("g=="));
        assert!(is_group_chat_id("abcd=="));
        assert!(!is_group_chat_id("+15550001"));
        assert!(!is_group_chat_id("0b6f8c1e-1111-2222-3333-444455556666"));
    }

    #[test]
    fn mentions() {
        let s = settings();
        let a = aliases();
        let me = json!({ "number": "+15550001", "start": 0, "length": 1 });
        let other = json!({ "uuid": "zzz", "start": 0, "length": 1 });
        let bare = json!({ "start": 0, "length": 1 });
        assert!(s.should_respond_in_group("\u{fffc} hi", std::slice::from_ref(&me), &a));
        assert!(!s.should_respond_in_group("\u{fffc} hi", std::slice::from_ref(&other), &a));
        assert!(s.should_respond_in_group("\u{fffc} hi", std::slice::from_ref(&bare), &a));
        assert!(s.should_respond_in_group("\u{fffc} hi", &[], &a));
        assert!(!s.should_respond_in_group("just chatting", &[], &a));
        assert!(s.should_respond_in_group("hey 15550001 look", &[], &a));
        assert!(s.should_respond_in_group("x", &[json!({ "author": { "uuid": "ABCD-UUID" }, "start": 9, "length": 1 })], &a));
        let mut open = settings();
        open.require_mention = false;
        assert!(open.should_respond_in_group("anything", &[], &a));

        assert_eq!(strip_bot_mention("\u{fffc} hello", &[me], &a), "hello");
        assert_eq!(strip_bot_mention("\u{fffc} hello", &[], &a), "hello");
        // Like nanobot: with no bot mention found, a leading placeholder goes.
        assert_eq!(strip_bot_mention("\u{fffc} hello", &[other], &a), "hello");
        assert_eq!(strip_bot_mention("hi \u{fffc}", &[json!({ "uuid": "zzz", "start": 3, "length": 1 })], &a), "hi \u{fffc}");
        // Offsets count UTF-16 units: the emoji is two.
        let m = json!({ "number": "+15550001", "start": 3, "length": 1 });
        assert_eq!(strip_bot_mention("😀 \u{fffc} hi", &[m], &a), "😀  hi");
        assert_eq!(leading_placeholder("  \u{fffc}x"), None);
    }

    #[test]
    fn markdown_styles() {
        let (t, s) = markdown_to_signal("**bold** and *it* `code`");
        assert_eq!(t, "bold and it code");
        assert_eq!(s, vec!["0:4:BOLD", "9:2:ITALIC", "12:4:MONOSPACE"]);
        let (t, s) = markdown_to_signal("# Title\n- one\n1. two\n> quote\n~~gone~~");
        assert_eq!(t, "Title\n• one\n1. two\nquote\ngone");
        assert_eq!(s, vec!["0:5:BOLD", "25:4:STRIKETHROUGH"]);
        let (t, s) = markdown_to_signal("```rust\nlet *x* = 1;\n```");
        assert_eq!(t, "let *x* = 1;\n");
        assert_eq!(s, vec!["0:13:MONOSPACE"]);
        assert_eq!(markdown_to_signal("[https://site.com](https://www.site.com/)").0, "https://www.site.com/");
        assert_eq!(markdown_to_signal("[docs](https://x.io)").0, "docs (https://x.io)");
        // snake_case words and a**b are not italic.
        assert_eq!(markdown_to_signal("my_var_name").1, Vec::<String>::new());
        assert_eq!(markdown_to_signal("😀 **b**").1, vec!["3:1:BOLD"]);
        let (t, _) = markdown_to_signal("| a | b |\n|---|---|\n| 1 | **22** |");
        assert_eq!(t, "a  b \n─  ──\n1  22");
    }

    #[test]
    fn styles_follow_chunks() {
        let plain = "aaaa bbbb";
        let chunks = vec!["aaaa".to_string(), "bbbb".to_string()];
        let parts = partition_styles(plain, &chunks, &["2:5:BOLD".into()]);
        assert_eq!(parts, vec![vec!["2:2:BOLD".to_string()], vec!["0:2:BOLD".to_string()]]);
    }

    #[test]
    fn utf16_offsets() {
        assert_eq!(utf16_to_byte("a😀b", 3), Some(5));
        assert_eq!(utf16_to_byte("a😀b", 2), None);
        assert_eq!(utf16_to_byte("ab", 2), Some(2));
    }
}
