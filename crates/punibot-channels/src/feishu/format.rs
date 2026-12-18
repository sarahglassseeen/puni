//! Message content, ported from nanobot's `feishu/runtime.py`:
//!
//! - outbound: pick `text`, `post` (rich text with links) or an
//!   `interactive` card (full Markdown: headings, tables, code), build
//!   them, format tool hints;
//! - inbound: text of `post`, `interactive` and share messages, files of
//!   posts, `@_user_N` mention placeholders.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

macro_rules! regex {
    ($pattern:expr) => {{
        static CELL: OnceLock<Regex> = OnceLock::new();
        re(&CELL, $pattern)
    }};
}

fn table_re() -> &'static Regex {
    regex!(r"(?m)((?:^[ \t]*\|.+\|[ \t]*\n)(?:^[ \t]*\|[-:\s|]+\|[ \t]*\n)(?:^[ \t]*\|.+\|[ \t]*\n?)+)")
}
fn code_block_re() -> &'static Regex {
    regex!(r"(```[\s\S]*?```)")
}
fn link_re() -> &'static Regex {
    regex!(r"\[([^\]]+)\]\((https?://[^\)]+)\)")
}

// ---------------------------------------------------------------------------
// Outbound

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Post,
    Card,
}

const TEXT_MAX_LEN: usize = 200;
const POST_MAX_LEN: usize = 2000;

/// Byte ranges of `*italic*` spans: a single `*` (no `*` next to it)
/// opening and closing around at least one character. `dotall`: the span
/// may cross lines.
fn single_star_spans(text: &str, dotall: bool) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let lone = |i: usize| b[i] == b'*' && (i == 0 || b[i - 1] != b'*') && b.get(i + 1) != Some(&b'*');
    let stars: Vec<usize> = (0..b.len()).filter(|&i| lone(i)).collect();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 1 < stars.len() {
        let (open, close) = (stars[i], stars[i + 1]);
        if close > open + 1 && (dotall || !text[open..close].contains('\n')) {
            spans.push((open, close));
            i += 2;
        } else {
            i += 1;
        }
    }
    spans
}

/// Which message type renders `content` best.
pub fn detect_format(content: &str) -> Format {
    let s = content.trim();
    let complex = regex!(r"(?m)```|^\|.+\|.*\n\s*\|[-:\s|]+\||^#{1,6}\s+");
    if complex.is_match(s) || s.chars().count() > POST_MAX_LEN {
        return Format::Card;
    }
    // Bold, italic, strikethrough and lists only render in cards.
    let simple = regex!(r"(?s)\*\*.+?\*\*|__.+?__|~~.+?~~");
    if simple.is_match(s) || !single_star_spans(s, true).is_empty() {
        return Format::Card;
    }
    if regex!(r"(?m)^[\s]*[-*+]\s+").is_match(s) || regex!(r"(?m)^[\s]*\d+\.\s+").is_match(s) {
        return Format::Card;
    }
    if link_re().is_match(s) {
        return Format::Post;
    }
    if s.chars().count() <= TEXT_MAX_LEN {
        Format::Text
    } else {
        Format::Post
    }
}

/// Remove bold/italic/strikethrough markers (table cells and headings do
/// not render Markdown).
pub fn strip_md(text: &str) -> String {
    let t = regex!(r"\*\*(.+?)\*\*").replace_all(text, "$1");
    let t = regex!(r"__(.+?)__").replace_all(&t, "$1");
    let t = t.into_owned();
    let mut out = String::with_capacity(t.len());
    let mut last = 0;
    for (open, close) in single_star_spans(&t, false) {
        out.push_str(&t[last..open]);
        out.push_str(&t[open + 1..close]);
        last = close + 1;
    }
    out.push_str(&t[last..]);
    regex!(r"~~(.+?)~~").replace_all(&out, "$1").into_owned()
}

/// A post (rich text) body: one paragraph per line, links as `a` tags.
pub fn markdown_to_post(content: &str) -> Value {
    let paragraphs: Vec<Value> = content
        .trim()
        .split('\n')
        .map(|line| {
            let mut elements = Vec::new();
            let mut last = 0;
            for c in link_re().captures_iter(line) {
                let m = c.get(0).expect("whole match");
                if m.start() > last {
                    elements.push(json!({ "tag": "text", "text": &line[last..m.start()] }));
                }
                elements.push(json!({ "tag": "a", "text": &c[1], "href": &c[2] }));
                last = m.end();
            }
            if last < line.len() {
                elements.push(json!({ "tag": "text", "text": &line[last..] }));
            }
            if elements.is_empty() {
                elements.push(json!({ "tag": "text", "text": "" }));
            }
            Value::Array(elements)
        })
        .collect();
    json!({ "zh_cn": { "content": paragraphs } })
}

/// A Markdown table as a card `table` element.
pub fn parse_table(table: &str) -> Option<Value> {
    let lines: Vec<&str> = table.trim().lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.len() < 3 {
        return None;
    }
    let split = |l: &str| l.trim_matches('|').split('|').map(|c| strip_md(c.trim())).collect::<Vec<String>>();
    let headers = split(lines[0]);
    let rows: Vec<Vec<String>> = lines[2..].iter().map(|l| split(l)).collect();
    let columns: Vec<Value> =
        headers.iter().enumerate().map(|(i, h)| json!({ "tag": "column", "name": format!("c{i}"), "display_name": h, "width": "auto" })).collect();
    let rows: Vec<Value> = rows
        .iter()
        .map(|r| {
            let m: Map<String, Value> = (0..headers.len()).map(|i| (format!("c{i}"), json!(r.get(i).cloned().unwrap_or_default()))).collect();
            Value::Object(m)
        })
        .collect();
    Some(json!({ "tag": "table", "page_size": rows.len() + 1, "columns": columns, "rows": rows }))
}

/// Replace code blocks with `\0CODEi\0` so tables and headings inside
/// them are left alone; returns the text and the blocks.
fn protect_code(content: &str) -> (String, Vec<String>) {
    let mut blocks = Vec::new();
    let protected = code_block_re()
        .replace_all(content, |c: &regex::Captures| {
            blocks.push(c[1].to_string());
            format!("\x00CODE{}\x00", blocks.len() - 1)
        })
        .into_owned();
    (protected, blocks)
}

fn restore_code(elements: &mut [Value], blocks: &[String]) {
    for el in elements.iter_mut().filter(|e| e["tag"] == "markdown") {
        let mut c = el["content"].as_str().unwrap_or("").to_string();
        for (i, b) in blocks.iter().enumerate() {
            c = c.replace(&format!("\x00CODE{i}\x00"), b);
        }
        el["content"] = json!(c);
    }
}

/// Headings become bold `div`s (cards have no heading tag); the text in
/// between stays Markdown.
pub fn split_headings(content: &str) -> Vec<Value> {
    let (protected, blocks) = protect_code(content);
    let mut elements = Vec::new();
    let mut last = 0;
    for c in regex!(r"(?m)^(#{1,6})\s+(.+)$").captures_iter(&protected) {
        let m = c.get(0).expect("whole match");
        let before = protected[last..m.start()].trim();
        if !before.is_empty() {
            elements.push(json!({ "tag": "markdown", "content": before }));
        }
        let text = strip_md(c[2].trim());
        let display = if text.is_empty() { String::new() } else { format!("**{text}**") };
        elements.push(json!({ "tag": "div", "text": { "tag": "lark_md", "content": display } }));
        last = m.end();
    }
    let rest = protected[last..].trim();
    if !rest.is_empty() {
        elements.push(json!({ "tag": "markdown", "content": rest }));
    }
    restore_code(&mut elements, &blocks);
    if elements.is_empty() {
        vec![json!({ "tag": "markdown", "content": content })]
    } else {
        elements
    }
}

/// Card elements for Markdown: tables as `table`, headings as bold divs,
/// the rest as `markdown`.
pub fn card_elements(content: &str) -> Vec<Value> {
    let (protected, blocks) = protect_code(content);
    let mut elements = Vec::new();
    let mut last = 0;
    for m in table_re().find_iter(&protected) {
        let before = &protected[last..m.start()];
        if !before.trim().is_empty() {
            elements.extend(split_headings(before));
        }
        elements.push(parse_table(m.as_str()).unwrap_or_else(|| json!({ "tag": "markdown", "content": m.as_str() })));
        last = m.end();
    }
    let rest = &protected[last..];
    if !rest.trim().is_empty() {
        elements.extend(split_headings(rest));
    }
    restore_code(&mut elements, &blocks);
    if elements.is_empty() {
        vec![json!({ "tag": "markdown", "content": content })]
    } else {
        elements
    }
}

/// Groups of elements with at most `max_tables` tables each (a card may
/// hold only one table, API error 11310).
pub fn split_by_tables(elements: Vec<Value>, max_tables: usize) -> Vec<Vec<Value>> {
    let mut groups = Vec::new();
    let mut current = Vec::new();
    let mut tables = 0;
    for el in elements {
        if el["tag"] == "table" {
            if tables >= max_tables {
                if !current.is_empty() {
                    groups.push(std::mem::take(&mut current));
                }
                tables = 0;
            }
            tables += 1;
        }
        current.push(el);
    }
    if !current.is_empty() || groups.is_empty() {
        groups.push(current);
    }
    groups
}

/// A card (JSON 1.0 form) holding these elements.
pub fn card(elements: Vec<Value>) -> Value {
    json!({ "config": { "wide_screen_mode": true }, "elements": elements })
}

/// Split a tool hint like `read_file("a, b"), exec("ls")` into one call
/// per line (only at top-level `, `).
pub fn tool_hint_lines(hint: &str) -> String {
    let mut parts = Vec::new();
    let mut buf = String::new();
    let (mut depth, mut quote, mut escaped) = (0usize, None::<char>, false);
    let chars: Vec<char> = hint.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        buf.push(ch);
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ',' if depth == 0 && chars.get(i + 1) == Some(&' ') => {
                parts.push(buf.trim().to_string());
                buf.clear();
            }
            _ => {}
        }
    }
    if !buf.is_empty() {
        parts.push(buf.trim().to_string());
    }
    parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n")
}

/// Tool hint lines, each with the configured prefix.
pub fn format_tool_hint(hint: &str, prefix: &str) -> String {
    tool_hint_lines(hint).lines().filter(|l| !l.trim().is_empty()).map(|l| format!("{prefix} {l}").trim_start().to_string()).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------
// Inbound content

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Text and image keys of a `post` message (`{"post": {...}}`, a direct
/// block, or per-language blocks).
pub fn post_content(content: &Value) -> (String, Vec<String>) {
    fn block(b: &Value) -> Option<(String, Vec<String>)> {
        let rows = b.get("content")?.as_array()?;
        let mut texts = Vec::new();
        let mut images = Vec::new();
        if !s(b, "title").is_empty() {
            texts.push(s(b, "title").to_string());
        }
        for el in rows.iter().filter_map(Value::as_array).flatten() {
            match s(el, "tag") {
                "text" | "a" => texts.push(s(el, "text").to_string()),
                "at" => texts.push(format!("@{}", Some(s(el, "user_name")).filter(|n| !n.is_empty()).unwrap_or("user"))),
                "code_block" => texts.push(format!("\n```{}\n{}\n```\n", s(el, "language"), s(el, "text"))),
                "img" if !s(el, "image_key").is_empty() => images.push(s(el, "image_key").to_string()),
                _ => {}
            }
        }
        Some((texts.join(" ").trim().to_string(), images))
    }
    let root = content.get("post").filter(|p| p.is_object()).unwrap_or(content);
    let found = |b: &Value| block(b).filter(|(t, i)| !t.is_empty() || !i.is_empty());
    if root.get("content").is_some() {
        if let Some(r) = found(root) {
            return r;
        }
    }
    for key in ["zh_cn", "en_us", "ja_jp"] {
        if let Some(r) = root.get(key).and_then(found) {
            return r;
        }
    }
    root.as_object().into_iter().flat_map(|m| m.values()).find_map(found).unwrap_or_default()
}

/// File attachments of a `post` (`files: [{file_key, file_name, is_folder}]`)
/// and the names of attached folders (which cannot be downloaded).
pub fn post_files(content: &Value) -> (Vec<Value>, Vec<String>) {
    fn files_in(b: &Value) -> Option<(Vec<Value>, Vec<String>)> {
        let list = b.as_object()?.get("files")?;
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for e in list.as_array().into_iter().flatten().filter(|e| e.is_object()) {
            if e.get("is_folder") == Some(&Value::Bool(true)) {
                folders.push(Some(s(e, "file_name")).filter(|n| !n.is_empty()).unwrap_or("folder").to_string());
            } else if !s(e, "file_key").is_empty() {
                files.push(e.clone());
            }
        }
        Some((files, folders))
    }
    let root = content.get("post").filter(|p| p.is_object()).unwrap_or(content);
    if let Some(r) = files_in(root) {
        return r;
    }
    for key in ["zh_cn", "en_us", "ja_jp"] {
        if let Some(r) = root.get(key).and_then(files_in) {
            return r;
        }
    }
    root.as_object().into_iter().flat_map(|m| m.values()).find_map(files_in).unwrap_or_default()
}

/// Text of shared chats/users, cards, calendar events, system and merged messages.
pub fn share_text(content: &Value, msg_type: &str) -> String {
    let parts = match msg_type {
        "share_chat" => vec![format!("[shared chat: {}]", s(content, "chat_id"))],
        "share_user" => vec![format!("[shared user: {}]", s(content, "user_id"))],
        "interactive" => interactive_text(content),
        "share_calendar_event" => vec![format!("[shared calendar event: {}]", s(content, "event_key"))],
        "system" => vec!["[system message]".to_string()],
        "merge_forward" => vec!["[merged forward messages]".to_string()],
        _ => vec![],
    };
    if parts.is_empty() {
        format!("[{msg_type}]")
    } else {
        parts.join("\n")
    }
}

/// `content` or `text` of a `{tag, content}` text object.
fn text_obj(v: &Value) -> &str {
    Some(s(v, "content")).filter(|t| !t.is_empty()).unwrap_or_else(|| s(v, "text"))
}

/// The text of an interactive card (titles, Markdown, buttons, tables, …).
pub fn interactive_text(content: &Value) -> Vec<String> {
    let mut parts = Vec::new();
    let Some(obj) = content.as_object() else {
        return match content.as_str() {
            Some(t) => match serde_json::from_str::<Value>(t) {
                Ok(v) if v.is_object() => interactive_text(&v),
                _ if !t.trim().is_empty() => vec![t.to_string()],
                _ => vec![],
            },
            None => vec![],
        };
    };
    if let Some(dsl) = obj.get("user_dsl").and_then(Value::as_str).and_then(|d| serde_json::from_str::<Value>(d).ok()).filter(Value::is_object) {
        let p = interactive_text(&dsl);
        if !p.is_empty() {
            return p;
        }
    }
    match obj.get("title") {
        Some(t @ Value::Object(_)) if !text_obj(t).is_empty() => parts.push(format!("title: {}", text_obj(t))),
        Some(Value::String(t)) => parts.push(format!("title: {t}")),
        _ => {}
    }
    if let Some(els) = obj.get("elements").and_then(Value::as_array) {
        for el in els {
            match el.as_array() {
                Some(row) => row.iter().for_each(|e| parts.extend(element_text(e))),
                None => parts.extend(element_text(el)),
            }
        }
    }
    for el in obj.get("body").and_then(|b| b.get("elements")).and_then(Value::as_array).into_iter().flatten() {
        parts.extend(element_text(el));
    }
    if let Some(card) = obj.get("card").filter(|c| c.as_object().is_some_and(|m| !m.is_empty())) {
        parts.extend(interactive_text(card));
    }
    if let Some(t) = obj.get("header").and_then(|h| h.get("title")).filter(|t| t.is_object()) {
        if !text_obj(t).is_empty() {
            parts.push(format!("title: {}", text_obj(t)));
        }
    }
    parts
}

fn element_text(el: &Value) -> Vec<String> {
    let mut parts = Vec::new();
    if !el.is_object() {
        return parts;
    }
    let children = |key: &str| el.get(key).and_then(Value::as_array).into_iter().flatten().flat_map(element_text).collect::<Vec<_>>();
    match s(el, "tag") {
        "markdown" | "lark_md" | "plain_text" if !s(el, "content").is_empty() => parts.push(s(el, "content").to_string()),
        "markdown" | "lark_md" | "plain_text" => {}
        "text" => match el.get("text") {
            Some(Value::String(t)) if !t.trim().is_empty() => parts.push(t.clone()),
            _ => {}
        },
        "div" => {
            match el.get("text") {
                Some(t @ Value::Object(_)) if !text_obj(t).is_empty() => parts.push(text_obj(t).to_string()),
                Some(Value::String(t)) => parts.push(t.clone()),
                _ => {}
            }
            for f in el.get("fields").and_then(Value::as_array).into_iter().flatten() {
                let c = f.get("text").map(|t| s(t, "content")).unwrap_or("");
                if !c.is_empty() {
                    parts.push(c.to_string());
                }
            }
        }
        "a" => {
            if !s(el, "href").is_empty() {
                parts.push(format!("link: {}", s(el, "href")));
            }
            if !s(el, "text").is_empty() {
                parts.push(s(el, "text").to_string());
            }
        }
        "button" => {
            let c = el.get("text").map(|t| s(t, "content")).unwrap_or("");
            if !c.is_empty() {
                parts.push(c.to_string());
            }
            let url = Some(s(el, "url")).filter(|u| !u.is_empty()).or_else(|| el.get("multi_url").map(|m| s(m, "url"))).unwrap_or("");
            if !url.is_empty() {
                parts.push(format!("link: {url}"));
            }
        }
        "img" => parts.push(el.get("alt").and_then(|a| a.get("content")).and_then(Value::as_str).unwrap_or("[image]").to_string()),
        "note" => parts.extend(children("elements")),
        "column_set" => {
            for col in el.get("columns").and_then(Value::as_array).into_iter().flatten() {
                parts.extend(col.get("elements").and_then(Value::as_array).into_iter().flatten().flat_map(element_text));
            }
        }
        "table" => {
            let columns: Vec<(String, String)> = el
                .get("columns")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|c| !s(c, "name").is_empty())
                .map(|c| (s(c, "name").to_string(), Some(s(c, "display_name")).filter(|d| !d.is_empty()).unwrap_or(s(c, "name")).to_string()))
                .collect();
            if !columns.is_empty() {
                parts.push(columns.iter().map(|(_, h)| h.as_str()).collect::<Vec<_>>().join(" | "));
            }
            for row in el.get("rows").and_then(Value::as_array).into_iter().flatten().filter(|r| r.is_object()) {
                let cell = |v: Option<&Value>| match v {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(t)) => t.trim().to_string(),
                    Some(Value::Array(a)) => a.iter().filter(|i| !i.is_null()).map(|i| i.as_str().map(str::to_string).unwrap_or_else(|| i.to_string()).trim().to_string()).collect::<Vec<_>>().join(" "),
                    Some(v) => v.to_string(),
                };
                let text = columns.iter().map(|(n, _)| cell(row.get(n))).collect::<Vec<_>>().join(" | ");
                if !text.trim().is_empty() {
                    parts.push(text.trim().to_string());
                }
            }
        }
        _ => parts.extend(children("elements")),
    }
    parts
}

// ---------------------------------------------------------------------------
// Mentions

/// One entry of `message.mentions`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mention {
    /// The placeholder in the text, e.g. `@_user_1`.
    pub key: String,
    pub name: String,
    pub open_id: String,
    pub user_id: String,
    /// Whether the mention carries an id at all.
    pub has_id: bool,
}

pub fn parse_mentions(message: &Value) -> Vec<Mention> {
    message
        .get("mentions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|m| {
            let id = m.get("id").filter(|i| i.is_object());
            Mention {
                key: s(m, "key").to_string(),
                name: s(m, "name").to_string(),
                open_id: id.map(|i| s(i, "open_id")).unwrap_or("").to_string(),
                user_id: id.map(|i| s(i, "user_id")).unwrap_or("").to_string(),
                has_id: id.is_some(),
            }
        })
        .collect()
}

/// Byte offsets where `key` appears not followed by `[A-Za-z0-9_]` (so
/// `@_user_1` does not match inside `@_user_10`).
fn key_positions(text: &str, key: &str) -> Vec<usize> {
    if key.is_empty() {
        return Vec::new();
    }
    text.match_indices(key)
        .map(|(i, _)| i)
        .filter(|&i| !text[i + key.len()..].chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect()
}

/// Whether a mention is the bot: its open id, or (when the bot's open id
/// is unknown) any `ou_` mention without a user id.
pub fn is_bot_mention(m: &Mention, bot_open_id: Option<&str>) -> bool {
    if !m.has_id {
        return false;
    }
    match bot_open_id.filter(|b| !b.is_empty()) {
        Some(bot) => m.open_id == bot,
        None => m.user_id.is_empty() && m.open_id.starts_with("ou_"),
    }
}

/// Whether a group message is meant for the bot: `@_all` or a bot mention.
pub fn is_bot_mentioned(raw_content: &str, mentions: &[Mention], bot_open_id: Option<&str>) -> bool {
    raw_content.contains("@_all") || mentions.iter().any(|m| is_bot_mention(m, bot_open_id))
}

/// Drop a leading `@bot` so commands such as `@bot /new` work.
pub fn strip_leading_bot_mention(text: &str, mentions: &[Mention], bot_open_id: Option<&str>) -> String {
    let candidate = text.trim_start();
    for m in mentions {
        if key_positions(candidate, &m.key).first() != Some(&0) || !is_bot_mention(m, bot_open_id) {
            continue;
        }
        let stripped = candidate[m.key.len()..].trim();
        return if stripped.is_empty() { text.to_string() } else { stripped.to_string() };
    }
    text.to_string()
}

/// Replace `@_user_N` placeholders with `@Name (open_id[, user id: …])`.
pub fn resolve_mentions(text: &str, mentions: &[Mention]) -> String {
    let mut text = text.to_string();
    for m in mentions {
        let positions = key_positions(&text, &m.key);
        if positions.is_empty() || !m.has_id {
            continue;
        }
        let name = if m.name.is_empty() { &m.key } else { &m.name };
        let replacement = match (m.open_id.is_empty(), m.user_id.is_empty()) {
            (false, false) => format!("@{name} ({}, user id: {})", m.open_id, m.user_id),
            (false, true) => format!("@{name} ({})", m.open_id),
            _ => format!("@{name}"),
        };
        for i in positions.into_iter().rev() {
            text.replace_range(i..i + m.key.len(), &replacement);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_detection() {
        assert_eq!(detect_format("hello"), Format::Text);
        assert_eq!(detect_format(&"word ".repeat(60)), Format::Post);
        assert_eq!(detect_format("see [docs](https://x.y/z)"), Format::Post);
        assert_eq!(detect_format("# Title\nbody"), Format::Card);
        assert_eq!(detect_format("```\ncode\n```"), Format::Card);
        assert_eq!(detect_format("| a | b |\n| - | - |\n| 1 | 2 |"), Format::Card);
        assert_eq!(detect_format("this is **bold**"), Format::Card);
        assert_eq!(detect_format("this is *italic*"), Format::Card);
        assert_eq!(detect_format("- one\n- two"), Format::Card);
        assert_eq!(detect_format("1. one"), Format::Card);
        assert_eq!(detect_format(&"x".repeat(2001)), Format::Card);
        assert_eq!(detect_format("2 * 3 = 6"), Format::Text);
    }

    #[test]
    fn strip_markdown_markers() {
        assert_eq!(strip_md("**Name** __Status__ *Notes* ~~State~~"), "Name Status Notes State");
        assert_eq!(strip_md("a ** b"), "a ** b");
    }

    #[test]
    fn tables_become_table_elements_with_plain_cells() {
        let t = parse_table("| **Name** | __Status__ | *Notes* | ~~State~~ |\n| --- | --- | --- | --- |\n| **Alice** | __Ready__ | *Fast* | ~~Old~~ |\n").unwrap();
        let names: Vec<&str> = t["columns"].as_array().unwrap().iter().map(|c| c["display_name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Name", "Status", "Notes", "State"]);
        assert_eq!(t["rows"], json!([{ "c0": "Alice", "c1": "Ready", "c2": "Fast", "c3": "Old" }]));
        assert_eq!(t["page_size"], 2);
    }

    #[test]
    fn headings_are_bold_divs_and_code_is_kept() {
        assert_eq!(split_headings("# **Important** *status* ~~update~~"), vec![json!({ "tag": "div", "text": { "tag": "lark_md", "content": "**Important status update**" } })]);
        let els = split_headings("# **Heading**\n\nBody with **bold** text.\n\n```python\n# not a heading\nprint('hi')\n```");
        assert_eq!(els[0]["text"]["content"], "**Heading**");
        assert_eq!(els[1]["tag"], "markdown");
        let body = els[1]["content"].as_str().unwrap();
        assert!(body.contains("Body with **bold** text.") && body.contains("```python\n# not a heading\nprint('hi')\n```"));
        assert_eq!(els.len(), 2);
    }

    #[test]
    fn card_elements_keep_fenced_tables_and_parse_others() {
        let fenced = card_elements("Before\n\n```\n| a | b |\n| - | - |\n| 1 | 2 |\n```\n\nAfter");
        assert!(fenced.iter().all(|e| e["tag"] != "table"));
        let joined: String = fenced.iter().filter_map(|e| e["content"].as_str()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("```\n| a | b |\n| - | - |\n| 1 | 2 |\n```"));
        let plain = card_elements("Before\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\nAfter");
        let tags: Vec<&str> = plain.iter().map(|e| e["tag"].as_str().unwrap()).collect();
        assert_eq!(tags, ["markdown", "table", "markdown"]);
    }

    #[test]
    fn one_table_per_card() {
        let t = || json!({ "tag": "table" });
        let m = || json!({ "tag": "markdown", "content": "x" });
        let groups = split_by_tables(vec![m(), t(), m(), t(), t()], 1);
        let shape: Vec<usize> = groups.iter().map(Vec::len).collect();
        assert_eq!(shape, [3, 1, 1]);
        assert_eq!(split_by_tables(vec![], 1), vec![Vec::<Value>::new()]);
    }

    #[test]
    fn post_from_markdown_links() {
        let p = markdown_to_post("see [docs](https://a.b/c) now\n\nend");
        assert_eq!(
            p["zh_cn"]["content"],
            json!([
                [{ "tag": "text", "text": "see " }, { "tag": "a", "text": "docs", "href": "https://a.b/c" }, { "tag": "text", "text": " now" }],
                [{ "tag": "text", "text": "" }],
                [{ "tag": "text", "text": "end" }]
            ])
        );
    }

    #[test]
    fn tool_hints_split_on_top_level_commas() {
        assert_eq!(tool_hint_lines(r#"read_file("a, b"), exec("ls (x, y)"), web_search(q='it\'s, ok')"#), "read_file(\"a, b\"),\nexec(\"ls (x, y)\"),\nweb_search(q='it\\'s, ok')");
        assert_eq!(format_tool_hint("a(), b()", "🔧"), "🔧 a(),\n🔧 b()");
        assert_eq!(tool_hint_lines("grep \"hello, world\", $ echo test"), "grep \"hello, world\",\n$ echo test");
    }

    #[test]
    fn post_content_shapes() {
        let wrapped = json!({ "post": { "zh_cn": { "title": "T", "content": [[{ "tag": "text", "text": "hi" }, { "tag": "at", "user_name": "Bo" }], [{ "tag": "img", "image_key": "img_1" }, { "tag": "code_block", "language": "py", "text": "x=1" }]] } } });
        let (text, images) = post_content(&wrapped);
        assert_eq!(text, "T hi @Bo \n```py\nx=1\n```");
        assert_eq!(images, ["img_1"]);
        let direct = json!({ "title": "", "content": [[{ "tag": "a", "text": "link", "href": "h" }]] });
        assert_eq!(post_content(&direct).0, "link");
        assert_eq!(post_content(&json!({ "en_us": { "content": [[{ "tag": "text", "text": "en" }]] } })).0, "en");
        assert_eq!(post_content(&json!({})), (String::new(), vec![]));
    }

    #[test]
    fn post_files_and_folders() {
        let c = json!({ "title": "", "content": [[{ "tag": "text", "text": "see attached" }]], "files": [
            { "file_key": "file_v3_1", "file_name": "doc.pdf", "is_folder": false },
            { "file_name": "Stuff", "is_folder": true },
            { "file_name": "nokey.txt" }
        ] });
        let (files, folders) = post_files(&c);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["file_key"], "file_v3_1");
        assert_eq!(folders, ["Stuff"]);
        assert_eq!(post_files(&json!({ "post": { "zh_cn": { "files": [{ "file_key": "k" }] } } })).0.len(), 1);
    }

    #[test]
    fn card_text_extraction() {
        let card = json!({
            "header": { "title": { "content": "Report" } },
            "elements": [
                { "tag": "markdown", "content": "**done**" },
                { "tag": "div", "text": { "content": "div text" }, "fields": [{ "text": { "content": "field" } }] },
                { "tag": "button", "text": { "content": "Open" }, "multi_url": { "url": "https://x" } },
                { "tag": "img", "alt": { "content": "pic" } },
                { "tag": "column_set", "columns": [{ "elements": [{ "tag": "plain_text", "content": "col" }] }] },
                { "tag": "table", "columns": [{ "name": "a", "display_name": "A" }], "rows": [{ "a": ["x", "y"] }] }
            ]
        });
        assert_eq!(interactive_text(&card), ["**done**", "div text", "field", "Open", "link: https://x", "pic", "col", "A", "x y", "title: Report"]);
        let dsl = json!({ "user_dsl": json!({ "body": { "elements": [{ "tag": "markdown", "content": "from dsl" }] } }).to_string() });
        assert_eq!(interactive_text(&dsl), ["from dsl"]);
        assert_eq!(share_text(&json!({ "chat_id": "oc_1" }), "share_chat"), "[shared chat: oc_1]");
        assert_eq!(share_text(&json!({}), "interactive"), "[interactive]");
    }

    fn mention(key: &str, name: &str, open_id: &str, user_id: &str) -> Mention {
        Mention { key: key.into(), name: name.into(), open_id: open_id.into(), user_id: user_id.into(), has_id: true }
    }

    #[test]
    fn bot_mentions() {
        let bot = Some("ou_bot123");
        assert!(is_bot_mentioned("hello", &[mention("@_user_1", "", "ou_bot123", "")], bot));
        assert!(!is_bot_mentioned("hello", &[mention("@_user_1", "", "ou_other", "")], bot));
        assert!(is_bot_mentioned("@_all hello", &[], bot));
        assert!(is_bot_mentioned("hi", &[mention("@_user_1", "", "ou_some_bot", "")], None));
        assert!(!is_bot_mentioned("hi", &[mention("@_user_1", "", "ou_user", "u_1")], None));
        assert!(!is_bot_mentioned("hi", &[], bot));
    }

    #[test]
    fn mentions_are_resolved() {
        let alice = mention("@_user_1", "Alice", "ou_a", "");
        assert_eq!(resolve_mentions("hello @_user_1, are you there?", std::slice::from_ref(&alice)), "hello @Alice (ou_a), are you there?");
        assert_eq!(resolve_mentions("@_user_1 said hi", &[mention("@_user_1", "Bob", "ou_abc", "uid_456")]), "@Bob (ou_abc, user id: uid_456) said hi");
        let no_id = Mention { key: "@_user_1".into(), name: "C".into(), ..Default::default() };
        assert_eq!(resolve_mentions("@_user_1 said hi", &[no_id]), "@_user_1 said hi");
        assert_eq!(resolve_mentions("@_user_1 and @_user_2", &[alice, mention("@_user_2", "Bob", "ou_b", "")]), "@Alice (ou_a) and @Bob (ou_b)");
        assert_eq!(resolve_mentions("hello", &[mention("@_user_99", "G", "ou_g", "")]), "hello");
        assert_eq!(resolve_mentions("", &[mention("@_user_1", "A", "ou_a", "")]), "");
    }

    #[test]
    fn leading_bot_mention_is_stripped() {
        let bot = mention("@_user_1", "nanobot", "ou_bot", "");
        let user = mention("@_user_10", "Alice", "ou_alice", "");
        assert_eq!(strip_leading_bot_mention("@_user_1 /new", std::slice::from_ref(&bot), Some("ou_bot")), "/new");
        let ms = [bot, user];
        let text = strip_leading_bot_mention("@_user_10 /new @_user_1", &ms, Some("ou_bot"));
        assert_eq!(resolve_mentions(&text, &ms), "@Alice (ou_alice) /new @nanobot (ou_bot)");
        assert_eq!(strip_leading_bot_mention("@_user_1", &ms, Some("ou_bot")), "@_user_1");
    }
}
