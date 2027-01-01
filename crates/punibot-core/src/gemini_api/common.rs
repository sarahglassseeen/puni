//! Pieces every protocol uses: prompts from chat turns, attachments, the
//! tool bridge and JSON mode on top of a generation, and streaming.

use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::gemini_web as gw;
use crate::providers::{ErrorKind, ProviderError, StreamChunk, ToolCall};

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Pause between simulated stream chunks.
pub async fn pace() {
    tokio::time::sleep(Duration::from_millis(12)).await;
}

/// Text in small pieces at word boundaries (`concat == text`).
pub fn split_chunks(text: &str) -> Vec<String> {
    let runes: Vec<char> = text.chars().collect();
    let ws = |c: char| c == ' ' || c == '\n' || c == '\t';
    let mut out = Vec::new();
    let mut start = 0;
    while start < runes.len() {
        let end = start + 8;
        if end >= runes.len() {
            out.push(runes[start..].iter().collect());
            break;
        }
        let mut boundary = None;
        let mut i = end;
        while i < runes.len() && i <= end + 10 {
            if ws(runes[i]) {
                boundary = Some(i + 1);
                break;
            }
            i += 1;
        }
        if boundary.is_none() {
            let mut i = end;
            while i > start {
                if ws(runes[i]) {
                    boundary = Some(i + 1);
                    break;
                }
                i -= 1;
            }
        }
        let b = boundary.filter(|b| *b > start && *b <= runes.len()).unwrap_or(end);
        out.push(runes[start..b].iter().collect());
        start = b;
    }
    out
}

pub fn decode_b64(data: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let d = data.trim();
    STANDARD.decode(d).or_else(|_| STANDARD_NO_PAD.decode(d)).or_else(|_| URL_SAFE.decode(d)).or_else(|_| URL_SAFE_NO_PAD.decode(d)).ok()
}

pub fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

pub fn ext_for_mime(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or("").trim().to_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "application/pdf" => ".pdf",
        "application/msword" => ".doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        "application/vnd.ms-excel" => ".xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => ".xlsx",
        "application/vnd.ms-powerpoint" => ".ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => ".pptx",
        "text/plain" => ".txt",
        "text/markdown" => ".md",
        "text/csv" => ".csv",
        "application/json" => ".json",
        "application/rtf" => ".rtf",
        "audio/mpeg" => ".mp3",
        "video/mp4" => ".mp4",
        _ => ".bin",
    }
}

/// A `data:<mime>;base64,<data>` URL.
pub fn data_url(url: &str) -> Option<(String, Vec<u8>)> {
    let rest = url.trim().strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    // Looked for in the text itself: some letters are longer or shorter in lower
    // case, and a place in that text is another one here, or none at all.
    const MARK: &[u8] = b";base64";
    let at = meta.as_bytes().windows(MARK.len()).position(|w| w.eq_ignore_ascii_case(MARK))?;
    let mime = if at == 0 { "application/octet-stream".to_string() } else { meta[..at].to_string() };
    Some((mime, decode_b64(data)?))
}

/// A file from base64 with a made-up name.
pub fn input_file(prefix: &str, n: usize, mime: &str, data: Vec<u8>, name: Option<&str>) -> gw::InputFile {
    let name = name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("{prefix}_{n}{}", ext_for_mime(mime)));
    gw::InputFile { name, mime: mime.to_string(), data }
}

/// A chat turn: "User" | "Model" | "System" and its text.
pub struct Turn {
    pub role: &'static str,
    pub text: String,
    pub files: usize,
}

pub fn role_of(role: &str) -> &'static str {
    match role.to_lowercase().as_str() {
        "assistant" | "model" => "Model",
        "system" | "developer" => "System",
        _ => "User",
    }
}

/// "System: …\n\nUser: …\nModel: …" (gemini-web-to-api's BuildPromptFromMessages).
pub fn build_prompt(turns: &[Turn], system: &str) -> String {
    let mut out = String::new();
    if !system.trim().is_empty() {
        out.push_str(&format!("System: {}\n\n", system.trim()));
    }
    for t in turns {
        let text = if t.text.trim().is_empty() && t.files > 0 { format!("[{} file(s) attached]", t.files) } else { t.text.clone() };
        out.push_str(&format!("{}: {text}\n", t.role));
    }
    out.trim().to_string()
}

pub fn call_line(name: &str, id: &str, input: &str) -> String {
    if id.is_empty() {
        format!("[Call Tool: {name} with Input: {input}]")
    } else {
        format!("[Call Tool: {name} with ID {id} and Input: {input}]")
    }
}

pub fn result_line(id: &str, text: &str) -> String {
    format!("[Tool Result for ID {id}]: {text}")
}

/// A streamed reply fed through an unbounded sender (sends never wait; the
/// sender reports closed once the client has gone).
pub fn pipe(content_type: &str) -> (super::http::Reply, mpsc::UnboundedSender<Vec<u8>>) {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
    let (utx, mut urx) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(b) = urx.recv().await {
            if tx.send(b).await.is_err() {
                break;
            }
        }
    });
    (super::http::Reply::Stream { status: 200, content_type: content_type.into(), rx }, utx)
}

/// "low" | "medium" | "high" from an effort name (`Err` for unknown ones).
pub fn effort(raw: Option<&str>) -> Result<Option<String>, String> {
    let e = raw.unwrap_or("").trim().to_lowercase();
    Ok(match e.as_str() {
        "" => None,
        "none" | "minimal" | "low" => Some("low".into()),
        "medium" => Some("medium".into()),
        "high" | "xhigh" | "max" => Some("high".into()),
        other => return Err(format!("unsupported thinking level \"{other}\": use low, medium, or high")),
    })
}

// ------------------------------------------------------------------ generation with streaming

/// What a live generation reports.
pub enum Ev {
    Reasoning(String),
    Text(String),
}

/// The token being written may still be a placeholder link: hold it back.
fn stable(text: &str) -> &str {
    // (Behind the last blank, which may be one of several bytes: U+00A0, U+3000.)
    let cut = text.trim_end_matches(|c: char| !c.is_whitespace()).len();
    let tail = &text[cut..];
    if tail.contains("http") || tail.contains("googleusercontent") {
        &text[..cut]
    } else {
        text
    }
}

/// Run a generation; with `emit`, its thinking labels and text go out as
/// they arrive (text only while it only grows). Returns the result and the
/// text already sent. `emit` returning false means the client left.
pub async fn generate(client: &gw::Client, prompt: &str, opts: &gw::Options, mut emit: Option<&mut (dyn FnMut(Ev) -> bool + Send)>) -> Result<(gw::Generated, String), ProviderError> {
    let (tx, mut rx) = mpsc::unbounded_channel::<StreamChunk>();
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let c = client.clone();
    let (p, o) = (prompt.to_string(), opts.clone());
    let live = emit.is_some();
    let task = tokio::spawn(async move { c.generate(&p, &o, live.then_some(tx), &mut cancel_rx).await });
    let mut partial = String::new();
    let mut sent = String::new();
    let mut diverged = false;
    while let Some(chunk) = rx.recv().await {
        let Some(emit) = emit.as_mut() else { continue };
        let ok = match chunk {
            StreamChunk::ReasoningDelta(r) => emit(Ev::Reasoning(r)),
            StreamChunk::TextDelta(d) => {
                partial.push_str(&d);
                let visible = gw::clean_generated_text(stable(&partial));
                if diverged || visible.len() <= sent.len() {
                    true
                } else if let Some(delta) = visible.strip_prefix(sent.as_str()) {
                    let delta = delta.to_string();
                    sent = visible;
                    emit(Ev::Text(delta))
                } else {
                    diverged = true;
                    true
                }
            }
            StreamChunk::Reset => {
                partial.clear();
                true
            }
            _ => true,
        };
        if !ok {
            let _ = cancel_tx.send(true);
        }
    }
    let result = task.await.map_err(|e| ProviderError::new(ErrorKind::Other, format!("generation task failed: {e}")))??;
    Ok((result, sent))
}

/// What is left to send of `full` after `sent` went out.
pub fn remainder(sent: &str, full: &str) -> String {
    if let Some(r) = full.strip_prefix(sent) {
        return r.to_string();
    }
    let common = sent.char_indices().zip(full.chars()).take_while(|((_, a), b)| a == b).last().map(|((i, c), _)| i + c.len_utf8()).unwrap_or(0);
    full[common..].to_string()
}

// ------------------------------------------------------------------ tool bridge

/// Tools as `{name, description, parameters}` for the bridge prompt.
pub fn bridge_tool(name: &str, description: &str, parameters: Option<&Value>) -> Value {
    json!({ "name": name, "description": description, "parameters": parameters.cloned().unwrap_or(Value::Null) })
}

/// A generation through the tool bridge: up to three tries when the reply
/// holds no usable call (or none when one is required).
pub async fn generate_with_tools(client: &gw::Client, conversation: &str, tools: &[Value], must_call: bool, opts: &gw::Options) -> Result<(gw::Generated, Vec<ToolCall>, String, String), ProviderError> {
    let mut base = gw::bridge_prompt(tools, conversation);
    if must_call {
        base.push_str("\n\nThe agent must call at least one function in this reply (choose \"tool_calls\").");
    }
    let mut opts = opts.clone();
    opts.bridge = true;
    let mut prompt = base.clone();
    let mut last = String::new();
    for _ in 0..3 {
        let (g, _) = generate(client, &prompt, &opts, None).await?;
        let why = match gw::parse_bridge(&g.reply.text, tools) {
            Ok((calls, _)) if calls.is_empty() && must_call => "the reply contained no tool call".to_string(),
            Ok((calls, content)) => return Ok((g, calls, content, base)),
            Err(why) => why,
        };
        last = why.clone();
        prompt = format!("{base}\n\n{}", gw::repair_note(&why));
    }
    Err(ProviderError::new(ErrorKind::Server, format!("gemini did not return a valid tool call after 3 attempts: {last}")))
}

// ------------------------------------------------------------------ JSON mode

/// `response_format` as (active, schema).
pub fn json_mode(format: Option<&Value>) -> Option<Option<Value>> {
    let f = format?;
    match f.get("type").and_then(Value::as_str)? {
        "json_object" => Some(None),
        "json_schema" => {
            let js = f.get("json_schema").filter(|v| !v.is_null());
            Some(js.and_then(|j| j.get("schema").filter(|s| !s.is_null()).cloned().or_else(|| Some(j.clone()))))
        }
        _ => None,
    }
}

pub fn json_prompt(schema: Option<&Value>, conversation: &str) -> String {
    let mut b = String::from("You are an OpenAI-compatible assistant running behind a bridge to Gemini web.\nRespond with JSON only. Do not use markdown code fences and do not write any text outside the JSON.\n");
    match schema {
        Some(s) => b.push_str(&format!("The reply must be a single JSON value that matches this JSON Schema:\n{s}\nSet every required property.\n")),
        None => b.push_str("The reply must be a single JSON object, with the fields the conversation asks for.\n"),
    }
    b.push_str("\nConversation:\n");
    b.push_str(conversation);
    b
}

/// The JSON value in a reply (whole, or the first object that parses).
pub fn extract_json(text: &str) -> Option<Value> {
    let t = gw::strip_auto_links(text).trim().to_string();
    let fenced = gw::strip_code_fence(&t);
    let forms: Vec<&str> = if fenced != t && !fenced.is_empty() { vec![t.as_str(), fenced.as_str()] } else { vec![t.as_str()] };
    for f in &forms {
        if let Some(v) = gw::parse_lenient(f) {
            return Some(v);
        }
    }
    for f in forms {
        let mut from = 0;
        while let Some(off) = f[from..].find('{') {
            let start = from + off;
            match gw::first_json_object(&f[start..]) {
                Some(obj) => {
                    if let Some(v) = gw::parse_lenient(obj) {
                        return Some(v);
                    }
                    from = start + obj.len();
                }
                None => break,
            }
        }
    }
    None
}

fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `Err` says why the reply does not fit the schema (top-level type and required keys).
pub fn validate_json(text: &str, schema: Option<&Value>) -> Result<Value, String> {
    let v = extract_json(text).ok_or("the reply is not valid JSON")?;
    let Some(schema) = schema else {
        return if v.is_object() { Ok(v) } else { Err(format!("the reply is a JSON {}, not a JSON object", kind_of(&v))) };
    };
    if let Some(want) = schema.get("type").and_then(Value::as_str) {
        let got = kind_of(&v);
        if got != want && !(want == "number" && got == "integer") {
            return Err(format!("the reply is a JSON {got}, want {want}"));
        }
    }
    let required: Vec<&str> = schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if !required.is_empty() {
        let Some(o) = v.as_object() else { return Err(format!("the reply is a JSON {}, want a JSON object with {}", kind_of(&v), required.join(", "))) };
        if let Some(k) = required.iter().find(|k| !o.contains_key(**k)) {
            return Err(format!("the reply is missing required key \"{k}\""));
        }
    }
    Ok(v)
}

pub fn json_repair(prompt: &str, why: &str, schema: Option<&Value>) -> String {
    let tail = match schema {
        Some(s) => format!(", matching this JSON Schema: {s}"),
        None => ", as a single JSON object".into(),
    };
    format!("{prompt}\n\nYour previous reply could not be used: {why}. Reply again with JSON only, with no markdown code fences and no text outside the JSON{tail}.")
}

/// Usage counts: Gemini's when it sent them, else estimates.
pub fn usage(prompt: &str, r: &gw::Reply) -> (i64, i64) {
    let p = if r.prompt_tokens > 0 { r.prompt_tokens } else { gw::estimate_tokens(prompt) };
    let c = if r.completion_tokens > 0 { r.completion_tokens } else { gw::estimate_tokens(&r.text) + gw::estimate_tokens(&r.reasoning) };
    (p, c)
}

/// Text plus markdown image links (when the reply carries images).
pub fn with_images(text: &str, images: &[gw::Image]) -> String {
    if images.is_empty() {
        return text.to_string();
    }
    let links = images.iter().map(|i| format!("![image]({})", i.url)).collect::<Vec<_>>().join("\n");
    if text.is_empty() {
        links
    } else {
        format!("{text}\n\n{links}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_json_and_remainders() {
        let t = "Hello there, this is a longer sentence\nwith lines.";
        assert_eq!(split_chunks(t).concat(), t);
        assert!(split_chunks(t).len() > 3);
        assert_eq!(extract_json("Sure:\n```json\n{\"a\":1}\n```").unwrap(), json!({"a":1}));
        assert_eq!(extract_json("x {\"a\": \"b\"} y {\"c\":2}").unwrap(), json!({"a":"b"}));
        let schema = json!({"type":"object","required":["name"]});
        assert_eq!(validate_json("{\"x\":1}", Some(&schema)).unwrap_err(), "the reply is missing required key \"name\"");
        assert!(validate_json("[1]", None).is_err());
        assert_eq!(remainder("Hello wor", "Hello world"), "ld");
        assert_eq!(remainder("Hello X", "Hello world"), "world");
        assert_eq!(stable("see http://googleusercontent.com/image_gen"), "see ");
        assert_eq!(data_url("data:image/png;base64,aGk=").unwrap(), ("image/png".to_string(), b"hi".to_vec()));
        assert_eq!(gw::estimate_tokens("abcdefgh"), 2);
        assert_eq!(gw::estimate_tokens("你好"), 2);
    }

    /// A panic here would end PUNI: positions hold for letters of any length.
    #[test]
    fn a_place_in_a_text_is_one_in_that_text() {
        let mime = |url: &str| data_url(url).map(|(mime, _)| mime);
        for (meta, want) in [
            // In lower case the first is shorter, the second longer.
            ("\u{212a};base64", "\u{212a}"),
            (&*format!("{};base64", "\u{130}".repeat(20)), &*"\u{130}".repeat(20)),
            ("image/PNG;BASE64", "image/PNG"),
            ("text/plain;charset=utf-8;Base64", "text/plain;charset=utf-8"),
            ("ảnh;base64", "ảnh"),
            (";base64", "application/octet-stream"),
        ] {
            assert_eq!(mime(&format!("data:{meta},aGk=")).as_deref(), Some(want), "{meta}");
        }
        for url in ["data:,aGk=", "data:text/plain,hi", "data:;base6,aGk=", "data:\u{212a};base64", "data:\u{212a};base64,?", "https://a.b/;base64,aGk="] {
            assert_eq!(mime(url), None, "{url}");
        }
        assert_eq!(stable("你好\u{3000}"), "你好\u{3000}");
        assert_eq!(stable("Giá\u{a0}http://googleusercontent.com/image_gen"), "Giá\u{a0}");
        assert_eq!((stable("một hai"), stable("x"), stable(""), stable("http://a")), ("một hai", "x", "", ""));
    }
}
