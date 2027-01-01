//! Gemini through the Gemini web app, signed in with the user's browser
//! cookies instead of an API key. A Rust port of the parts of
//! gemini-web-to-api (https://github.com/ntthanh2603/gemini-web-to-api, MIT,
//! © Nguyễn Tuấn Thành) that a chat agent needs:
//!
//! - the session: the Gemini app page gives the `SNlM0e` token, build label,
//!   session id and language; `RotateCookies` renews `__Secure-1PSIDTS`;
//!   cookies Google sets on any answer are kept, and the live cookie header is
//!   saved in `<data>/auth/gemini_web.json` so a restart resumes it while the
//!   configured cookie is unchanged;
//! - the account's models, from the `otAQ7b` (GetUserStatus) RPC, with their
//!   routing ids, capacity and model numbers;
//! - one `StreamGenerate` call per model request, read as it streams (thinking
//!   labels and text are forwarded live), with Redo-style retries for stalls,
//!   server errors and Gemini's canned error replies;
//! - image attachments through the resumable upload of content-push;
//! - the tool bridge: Gemini Web has no function calling, so the tools and the
//!   conversation go into one prompt that asks for the agent's next message as
//!   JSON (`{"tool_calls": [...]}` or `{"content": "..."}`), which is parsed back
//!   into tool calls, with a repair note and another try when a call is unusable.
//!
//! - the web tools (`media.rs`): generated images (downloaded with the
//!   cookies), canvas documents, music and video (polled through the
//!   conversation history, then downloaded);
//! - [`Client`], the whole surface for other callers: the local API server
//!   (`crate::gemini_api`) speaks OpenAI, Claude and Gemini on top of it.
//!
//! The provider's "API key" is the Cookie header copied from Gemini Web (or just
//! the `__Secure-1PSID` value); `authUser` picks the `/u/N/` account slot.

mod media;
pub use media::*;

use crate::config::ResolvedModelRuntime;
use crate::providers::{client_for, ErrorKind, LlmResponse, LlmUsage, ProviderError, StreamChunk, ToolCall};
use base64::Engine;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const DEFAULT_BASE: &str = "https://gemini.google.com";
const ROTATE_URL: &str = "https://accounts.google.com/RotateCookies";
const UPLOAD_URL: &str = "https://content-push.googleapis.com/upload";
/// The fixed credentials of Gemini Web's upload widget (public, in the app).
const UPLOAD_AUTH: &str = "Basic c2F2ZXM6cyNMdGhlNmxzd2F2b0RsN3J1d1U=";
const MODEL_HEADER: &str = "x-goog-ext-525001261-jspb";
const USER_STATUS_RPC: &str = "otAQ7b";
/// A session older than this is set up again before the next request.
const SESSION_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const MAX_ATTEMPTS: usize = 3;
const MAX_BRIDGE_ATTEMPTS: usize = 3;
const FIRST_RESPONSE_TIMEOUT: Duration = Duration::from_secs(180);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Music and video answers may take minutes before the first byte.
const TOOL_STREAM_TIMEOUT: Duration = Duration::from_secs(600);
const MEDIA_POLL: Duration = Duration::from_secs(10);
const MAX_IMAGE_BYTES: usize = 50 << 20;
const MAX_AUDIO_BYTES: usize = 50 << 20;
const MAX_VIDEO_BYTES: usize = 100 << 20;
/// Images sent with one request.
const MAX_UPLOADS: usize = 8;

/// Canned failure answers: retried like the web app's "Redo".
const ERROR_REPLIES: &[&str] = &[
    "I seem to be encountering an error. Can I try something else for you?",
    "I encountered an error doing what you asked. Could you try again?",
    "I'm having a hard time fulfilling your request. Can I help you with something else instead?",
    "Something went wrong. Please try again.",
    "Sorry, something went wrong. Please try your request again.",
    "Something went wrong.",
];

// ------------------------------------------------------------------ models

/// A model of the signed-in account, with what selecting it takes.
#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// Public name, e.g. "gemini-3-pro".
    pub id: String,
    pub display: String,
    /// Routing id sent in the model header.
    pub model_id: String,
    pub capacity: i64,
    pub capacity_field: i64,
    pub model_number: i64,
    pub aliases: Vec<String>,
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn at(v: &Value, i: usize) -> &Value {
    v.get(i).unwrap_or(&Value::Null)
}

fn first_string(v: &Value, idx: &[usize]) -> String {
    idx.iter().filter_map(|i| v.get(*i).and_then(Value::as_str)).map(str::trim).find(|s| !s.is_empty()).unwrap_or("").to_string()
}

/// Every JSON value in a batchexecute / StreamGenerate body (after the
/// `)]}'` guard; frame lengths are numbers and are skipped by the caller).
fn json_values(body: &str) -> Vec<Value> {
    let body = body.trim_start();
    let body = body.strip_prefix(")]}'").unwrap_or(body);
    let mut out = Vec::new();
    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Value>();
    loop {
        match stream.next() {
            Some(Ok(v)) => out.push(v),
            Some(Err(_)) => break,
            None => break,
        }
    }
    out
}

fn collect_records(v: &Value, rpc: &str, out: &mut Vec<Value>) {
    let Some(items) = v.as_array() else { return };
    if items.len() >= 2 {
        let marker = items[0].as_str().unwrap_or("");
        if marker == "wrb.fr" || marker == "er" {
            if items[1].as_str() == Some(rpc) {
                out.push(v.clone());
            }
            return;
        }
    }
    for item in items {
        collect_records(item, rpc, out);
    }
}

/// Account capacity from the tier and capability flags (Gemini-API's
/// `AvailableModel.compute_capacity`).
fn account_capacity(tiers: &Value, caps: &Value) -> (i64, i64) {
    let has = |list: &Value, want: i64| list.as_array().is_some_and(|l| l.iter().any(|f| int(f) == Some(want)));
    if has(tiers, 21) {
        (1, 13)
    } else if has(tiers, 22) {
        (2, 13)
    } else if has(caps, 115) {
        (4, 12)
    } else if has(tiers, 16) || has(caps, 106) {
        (3, 12)
    } else if has(tiers, 8) || has(caps, 19) {
        (2, 12)
    } else {
        (1, 12)
    }
}

fn slug(value: &str) -> String {
    static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9.]+").unwrap());
    SEP.replace_all(&value.trim().to_lowercase(), "-").trim_matches('-').to_string()
}

fn prefixed(value: &str) -> String {
    if value.starts_with("gemini-") {
        value.to_string()
    } else {
        format!("gemini-{value}")
    }
}

/// The public name of a model and every name it may be asked for by.
fn model_names(model_id: &str, category: &str, display: &str) -> (String, Vec<String>) {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(\d+)(?:\.\d+)?\b").unwrap());
    let mut aliases = std::collections::BTreeSet::new();
    let mut add = |v: &str| {
        let v = v.trim().to_lowercase();
        if !v.is_empty() {
            aliases.insert(v);
        }
    };
    add(model_id);
    for value in [category, display] {
        if value.is_empty() {
            continue;
        }
        add(value);
        add(&slug(value));
        add(&prefixed(slug(value).trim_start_matches("gemini-")));
    }
    if !category.is_empty() {
        if let Some(c) = VERSION.captures(display) {
            add(&format!("gemini-{}-{}", &c[0], slug(category)));
            add(&format!("gemini-{}-{}", &c[1], slug(category)));
        }
    }
    let source = if display.is_empty() { category } else { display };
    let name = if source.is_empty() { prefixed(&model_id.to_lowercase()) } else { prefixed(slug(source).trim_start_matches("gemini-")) };
    add(&name);
    (name, aliases.into_iter().collect())
}

/// The account's models from a GetUserStatus (`otAQ7b`) reply.
pub fn parse_models(body: &str) -> Result<Vec<Model>, String> {
    let mut records = Vec::new();
    for v in json_values(body) {
        collect_records(&v, USER_STATUS_RPC, &mut records);
    }
    let mut models: Vec<Model> = Vec::new();
    let mut skipped = 0;
    for record in &records {
        if let Some(code) = at(record, 5).as_array().and_then(|r| r.first()).and_then(int).filter(|c| *c != 0) {
            return Err(format!("Gemini model discovery was refused (code {code}); copy the cookies again from Gemini Web"));
        }
        let status: Value = match at(record, 2) {
            Value::String(s) => serde_json::from_str(s).map_err(|_| "invalid Gemini user status".to_string())?,
            v @ Value::Array(_) => v.clone(),
            _ => return Err("Gemini model discovery returned no user status".into()),
        };
        if !at(&status, 14).is_null() {
            let code = int(at(&status, 14)).ok_or("invalid Gemini account status")?;
            if code != 1000 {
                return Err(format!("this Gemini account cannot choose models (status {code}); check it on gemini.google.com"));
            }
        }
        let (capacity, capacity_field) = account_capacity(at(&status, 16), at(&status, 17));
        for entry in at(&status, 15).as_array().into_iter().flatten() {
            let model_id = first_string(entry, &[0]);
            if model_id.is_empty() || models.iter().any(|m| m.model_id == model_id) {
                skipped += 1;
                continue;
            }
            let category = first_string(entry, &[1, 10]);
            let display = first_string(entry, &[11, 19, 1]);
            let (mut name, aliases) = model_names(&model_id, &category, &display);
            if models.iter().any(|m| m.id == name) {
                name = format!("{name}-{}", model_id.chars().take(8).collect::<String>().to_lowercase());
            }
            let raw_number = if at(entry, 17).is_null() { at(entry, 9) } else { at(entry, 17) };
            let model_number = if raw_number.is_null() { 1 } else { int(raw_number).unwrap_or(0) };
            if model_number <= 0 {
                skipped += 1;
                continue;
            }
            models.push(Model { id: name, display, model_id, capacity, capacity_field, model_number, aliases });
        }
    }
    if models.is_empty() {
        return Err(if skipped > 0 { "Gemini listed no usable models".into() } else { "Gemini listed no models".into() });
    }
    Ok(models)
}

/// The model asked for (public name, routing id or alias; empty: the first).
pub fn resolve_model<'a>(requested: &str, models: &'a [Model]) -> Result<&'a Model, String> {
    let ids = || models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join(", ");
    if models.is_empty() {
        return Err("no Gemini models available; check the cookies".into());
    }
    let mut want = requested.trim().to_lowercase();
    if want.is_empty() || want == "auto" || want == "default" {
        return Ok(&models[0]);
    }
    if want == "gemini-advanced" {
        want = "gemini-pro".into();
    }
    let exact: Vec<&Model> = models.iter().filter(|m| m.id.eq_ignore_ascii_case(&want) || m.model_id.eq_ignore_ascii_case(&want)).collect();
    let found = if exact.is_empty() { models.iter().filter(|m| m.aliases.iter().any(|a| *a == want)).collect() } else { exact };
    match found.len() {
        1 => Ok(found[0]),
        0 => Err(format!("Gemini Web has no model \"{requested}\"; available: {}", ids())),
        _ => Err(format!("\"{requested}\" matches more than one Gemini model; available: {}", ids())),
    }
}

/// Effort name to Gemini Web's thinking level.
fn thinking_level(effort: Option<&str>) -> i64 {
    match effort.unwrap_or("").trim().to_lowercase().as_str() {
        "medium" => 4,
        "high" | "xhigh" | "max" => 2,
        _ => 1,
    }
}

/// The headers that select the model for one request.
fn model_headers(model: &Model, request_id: &str, generation_id: &str, thinking: i64) -> Result<Vec<(String, String)>, ProviderError> {
    if model.model_id.is_empty() || model.model_number <= 0 || model.capacity <= 0 || !(model.capacity_field == 12 || model.capacity_field == 13) {
        return Err(ProviderError::new(ErrorKind::BadRequest, format!("model '{}' has incomplete Gemini routing information", model.id)));
    }
    let offset = (model.capacity_field - 12) as usize;
    let mut header = vec![Value::Null; 17 + offset];
    header[0] = json!(1);
    header[4] = json!(model.model_id);
    header[7] = json!(0);
    header[8] = json!([4, 5, 6, 8]);
    header[(model.capacity_field - 1) as usize] = json!(model.capacity);
    header[14 + offset] = json!(model.model_number);
    header[15 + offset] = json!(thinking);
    header[16 + offset] = json!(generation_id);
    Ok(vec![
        (MODEL_HEADER.into(), Value::Array(header).to_string()),
        ("x-goog-ext-525005358-jspb".into(), json!([request_id, 1]).to_string()),
        ("x-goog-ext-73010989-jspb".into(), "[0]".into()),
        ("x-goog-ext-73010990-jspb".into(), "[0,0,0]".into()),
    ])
}

/// The inner request array of StreamGenerate (81 fields).
fn build_inner(prompt: &str, files: &[(String, String)], model_number: i64, language: &str, request_id: &str, thinking: i64) -> Value {
    let message = if files.is_empty() {
        json!([prompt])
    } else {
        let data: Vec<Value> = files.iter().map(|(id, name)| json!([[id], name])).collect();
        json!([prompt, 0, null, data, null, null, 0])
    };
    let mut inner = vec![Value::Null; 81];
    inner[0] = message;
    inner[1] = json!([language]);
    inner[2] = json!(["", "", "", null, null, null, null, null, null, ""]);
    inner[6] = json!([1]);
    inner[7] = json!(1);
    inner[10] = json!(1);
    inner[11] = json!(0);
    inner[17] = json!([[0]]);
    inner[18] = json!(0);
    inner[27] = json!(1);
    inner[30] = json!([4]);
    inner[41] = json!([1]);
    inner[53] = json!(0);
    inner[59] = json!(request_id);
    inner[61] = json!([]);
    inner[68] = json!(1);
    inner[79] = json!(model_number);
    inner[80] = json!(thinking);
    Value::Array(inner)
}

// ------------------------------------------------------------------ cookies

/// A cookie set on a response.
#[derive(Debug, Clone, PartialEq)]
pub struct SetCookie {
    pub name: String,
    pub value: String,
    pub deleted: bool,
}

fn set_cookies(headers: &reqwest::header::HeaderMap) -> Vec<SetCookie> {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(parse_set_cookie)
        .collect()
}

fn parse_set_cookie(line: &str) -> Option<SetCookie> {
    let mut parts = line.split(';');
    let (name, value) = parts.next()?.trim().split_once('=')?;
    let mut deleted = false;
    for attr in parts {
        let (k, v) = attr.trim().split_once('=').unwrap_or((attr.trim(), ""));
        match k.trim().to_ascii_lowercase().as_str() {
            "max-age" => deleted |= v.trim().parse::<i64>().is_ok_and(|n| n <= 0),
            // Google deletes cookies with an expiry in 1990 or 1970.
            "expires" => deleted |= v.contains("1970") || v.contains("1990"),
            _ => {}
        }
    }
    (!name.trim().is_empty()).then(|| SetCookie { name: name.trim().to_string(), value: value.trim().to_string(), deleted })
}

/// Cookie name/value pairs in order of first appearance (a repeated name keeps
/// its first position and its last value).
fn parse_cookie_header(header: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for pair in header.split(';') {
        let Some((name, value)) = pair.trim().split_once('=') else { continue };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        match out.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => slot.1 = value.trim().to_string(),
            None => out.push((name.to_string(), value.trim().to_string())),
        }
    }
    out
}

fn join_cookies(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ")
}

/// Several Cookie headers as one; later headers win.
pub fn merge_cookie_headers(headers: &[&str]) -> String {
    let mut out: Vec<(String, String)> = Vec::new();
    for h in headers {
        for (n, v) in parse_cookie_header(h) {
            match out.iter_mut().find(|(name, _)| *name == n) {
                Some(slot) => slot.1 = v,
                None => out.push((n, v)),
            }
        }
    }
    join_cookies(&out)
}

/// `header` with a response's cookies applied; `true` when it changed.
pub fn apply_set_cookies(header: &str, cookies: &[SetCookie]) -> (String, bool) {
    let mut pairs = parse_cookie_header(header);
    let mut changed = false;
    for c in cookies {
        let pos = pairs.iter().position(|(n, _)| *n == c.name);
        match (c.deleted, pos) {
            (true, Some(i)) => {
                pairs.remove(i);
                changed = true;
            }
            (true, None) => {}
            (false, None) => {
                pairs.push((c.name.clone(), c.value.clone()));
                changed = true;
            }
            (false, Some(i)) if pairs[i].1 != c.value => {
                pairs[i].1 = c.value.clone();
                changed = true;
            }
            _ => {}
        }
    }
    (join_cookies(&pairs), changed)
}

pub fn cookie_value(header: &str, name: &str) -> Option<String> {
    parse_cookie_header(header).into_iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

/// What the user pasted, as a Cookie header: a full header ("a=b; c=d"),
/// a "Cookie:" line, or a bare `__Secure-1PSID` value.
pub fn normalize_cookie_input(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("Cookie:").or_else(|| s.strip_prefix("cookie:")).unwrap_or(s).trim();
    let s = s.trim_matches(|c| c == '"' || c == '\'');
    if s.is_empty() {
        return String::new();
    }
    if s.contains('=') {
        join_cookies(&parse_cookie_header(s))
    } else {
        format!("__Secure-1PSID={s}")
    }
}

/// The Cookie header in an exported file: a plain header or "Cookie:" line,
/// a Netscape `cookies.txt`, a browser-extension JSON export (`[{name,
/// value, domain}]`), or `{"cookies": "…"}`. Only Google's cookies are kept.
pub fn cookie_header_from_file(text: &str) -> Result<String, String> {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Err("the file is empty".into());
    }
    let google = |domain: &str| {
        let d = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        d.is_empty() || d == "google.com" || d.ends_with(".google.com")
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        match &v {
            Value::Array(items) => {
                for c in items {
                    let (Some(name), Some(value)) = (c.get("name").and_then(Value::as_str), c.get("value").and_then(Value::as_str)) else { continue };
                    if google(c.get("domain").and_then(Value::as_str).unwrap_or("")) {
                        pairs.push((name.to_string(), value.to_string()));
                    }
                }
            }
            Value::Object(o) => {
                if let Some(h) = ["cookies", "cookie", "Cookie", "GEMINI_COOKIES"].iter().find_map(|k| o.get(*k)).and_then(Value::as_str) {
                    pairs = parse_cookie_header(&normalize_cookie_input(h));
                }
            }
            Value::String(h) => pairs = parse_cookie_header(&normalize_cookie_input(h)),
            _ => {}
        }
    } else if text.lines().any(|l| l.split('\t').count() >= 7) {
        // Netscape: domain, flag, path, secure, expiry, name, value.
        for line in text.lines() {
            let line = line.trim_start_matches("#HttpOnly_");
            if line.starts_with('#') {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() >= 7 && google(f[0]) {
                pairs.push((f[5].trim().to_string(), f[6].trim().to_string()));
            }
        }
    } else {
        // A header: the "Cookie:" line of a copied request, or the line with
        // the session cookie, or the whole text.
        let line = text
            .lines()
            .find(|l| l.trim_start().to_ascii_lowercase().starts_with("cookie:"))
            .or_else(|| text.lines().find(|l| l.contains("__Secure-1PSID")))
            .unwrap_or(text);
        pairs = parse_cookie_header(&normalize_cookie_input(line));
    }
    let mut merged: Vec<(String, String)> = Vec::new();
    for (n, v) in pairs {
        match merged.iter_mut().find(|(name, _)| *name == n) {
            Some(slot) => slot.1 = v,
            None => merged.push((n, v)),
        }
    }
    let header = join_cookies(&merged);
    if cookie_value(&header, "__Secure-1PSID").is_none_or(|v| v.is_empty()) {
        return Err("no __Secure-1PSID cookie for google.com in the file".into());
    }
    Ok(header)
}

fn fingerprint(text: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    d.as_ref().iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// `<data>/auth/gemini_web.json`: the live cookie header per configured cookie.
fn saved_path() -> std::path::PathBuf {
    crate::config::data_dir().join("auth").join("gemini_web.json")
}

fn load_saved(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(saved_path()).ok()?;
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    v.get(key)?.get("cookie")?.as_str().map(str::to_string)
}

fn save_live(key: &str, cookie: &str) {
    let path = saved_path();
    let mut v: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok()).unwrap_or_else(|| json!({}));
    if v.get(key).and_then(|e| e.get("cookie")).and_then(Value::as_str) == Some(cookie) {
        return;
    }
    v[key] = json!({ "cookie": cookie, "savedAt": chrono::Utc::now().to_rfc3339() });
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default());
}

// ------------------------------------------------------------------ session

#[derive(Debug, Clone)]
struct Session {
    at: String,
    cookie: String,
    push_id: String,
    build_label: String,
    session_id: String,
    language: String,
    generation_id: String,
    models: Vec<Model>,
    made: Instant,
}

/// Live sessions by configured cookie (+ account slot + base URL).
static SESSIONS: LazyLock<tokio::sync::Mutex<HashMap<String, Session>>> = LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));

struct Account {
    /// Where the session is kept and saved.
    key: String,
    configured: String,
    auth_user: String,
    base: String,
}

impl Account {
    fn from_runtime(rt: &ResolvedModelRuntime) -> Result<Self, ProviderError> {
        let configured = normalize_cookie_input(&rt.api_key);
        if configured.is_empty() {
            return Err(ProviderError::new(
                ErrorKind::NoApiKey,
                "Gemini Web needs your browser cookies: open Settings → Providers → Gemini Web and paste the Cookie header from gemini.google.com.",
            ));
        }
        // The name of a variable that is not set is no cookie, also where only one of
        // them is taken from there.
        let cookies = parse_cookie_header(&configured);
        if let Some(why) = crate::config::unset_env(&crate::config::provider_label(&rt.provider_name), &rt.api_base, cookies.iter().map(|(_, v)| v)) {
            return Err(ProviderError::new(ErrorKind::NoApiKey, why));
        }
        let auth_user = rt.account.clone().unwrap_or_default().trim().to_string();
        let base = rt.api_base.trim().trim_end_matches('/').to_string();
        let base = if base.is_empty() { DEFAULT_BASE.to_string() } else { base };
        if base != DEFAULT_BASE {
            allow_origin(&base);
        }
        let key = fingerprint(&format!("{configured}|{auth_user}|{base}"));
        Ok(Self { key, configured, auth_user, base })
    }

    /// An endpoint under the base, in the `/u/N/` account slot when set.
    fn url(&self, path: &str) -> String {
        if self.auth_user.is_empty() {
            format!("{}{path}", self.base)
        } else {
            format!("{}/u/{}{path}", self.base, self.auth_user)
        }
    }

    fn source_path(&self) -> String {
        if self.auth_user.is_empty() {
            "/app".into()
        } else {
            format!("/u/{}/app", self.auth_user)
        }
    }

    fn is_google(&self) -> bool {
        self.base == DEFAULT_BASE
    }
}

fn page_headers(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8")
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Cache-Control", "max-age=0")
        .header("Origin", "https://gemini.google.com")
        .header("Sec-Ch-Ua", "\"Not_A Brand\";v=\"8\", \"Chromium\";v=\"120\", \"Google Chrome\";v=\"120\"")
        .header("Sec-Ch-Ua-Mobile", "?0")
        .header("Sec-Ch-Ua-Platform", "\"Windows\"")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-User", "?1")
        .header("Upgrade-Insecure-Requests", "1")
        .header("X-Same-Domain", "1")
        .header("User-Agent", UA)
}

fn net_err(what: &str, e: reqwest::Error) -> ProviderError {
    let kind = if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::Network };
    ProviderError::new(kind, format!("{what}: {e}"))
}

/// Ask Google for a fresh `__Secure-1PSIDTS`; the header with it applied.
async fn rotate_cookies(http: &reqwest::Client, cookie: &str) -> Option<String> {
    let mut pair = Vec::new();
    for name in ["__Secure-1PSID", "__Secure-1PSIDTS"] {
        if let Some(v) = cookie_value(cookie, name) {
            pair.push(format!("{name}={v}"));
        }
    }
    let resp = http
        .post(ROTATE_URL)
        .header("Content-Type", "application/json")
        .header("User-Agent", UA)
        .header("Cookie", pair.join("; "))
        .body(r#"[000,"-0000000000000000000"]"#)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let (header, _) = apply_set_cookies(cookie, &set_cookies(resp.headers()));
    Some(header)
}

/// Set up a session: the app page's tokens, then the account's models.
async fn open_session(http: &reqwest::Client, acc: &Account, cookie: &str) -> Result<Session, ProviderError> {
    let mut cookie = cookie.to_string();
    if acc.is_google() {
        // The landing page hands out NID and friends, as for a browser.
        if let Ok(r) = page_headers(http.get(format!("{DEFAULT_BASE}/?hl=en"))).header("Sec-Fetch-Site", "none").header("Cookie", &cookie).timeout(Duration::from_secs(30)).send().await {
            cookie = apply_set_cookies(&cookie, &set_cookies(r.headers())).0;
        }
    }
    let resp = page_headers(http.get(format!("{}?hl=en", acc.url("/app"))))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Referer", "https://gemini.google.com/")
        .header("Cookie", &cookie)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| net_err("could not reach Gemini Web", e))?;
    cookie = apply_set_cookies(&cookie, &set_cookies(resp.headers())).0;
    let status = resp.status().as_u16();
    let body = resp.text().await.map_err(|e| net_err("could not read Gemini Web", e))?;
    if status >= 500 {
        return Err(ProviderError::from_status(status, None, "Gemini Web is not available"));
    }
    let find = |re: &str| Regex::new(re).ok().and_then(|r| r.captures(&body)).map(|c| c[1].to_string());
    let Some(at) = find(r#""SNlM0e":"([^"]+)""#).or_else(|| find(r#"\["SNlM0e","([^"]+)"\]"#)) else {
        let msg = if body.contains("Sign in") || body.contains("accounts.google.com") {
            "Gemini Web did not accept the cookies (signed out or expired). Copy the Cookie header from gemini.google.com again."
        } else {
            "Gemini Web did not return a session token (SNlM0e); copy the Cookie header from gemini.google.com again."
        };
        return Err(ProviderError::new(ErrorKind::Auth, msg));
    };
    let mut s = Session {
        at,
        cookie,
        push_id: find(r#""qKIAYe":"([^"]+)""#).unwrap_or_else(|| "feeds/mcudyrk2a4khkz".into()),
        build_label: find(r#""cfb2h":"([^"]+)""#).unwrap_or_default(),
        session_id: find(r#""FdrFJe":"([^"]+)""#).unwrap_or_default(),
        language: find(r#""TuX5cc":"([^"]+)""#).unwrap_or_else(|| "en".into()),
        generation_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
        models: Vec::new(),
        made: Instant::now(),
    };
    s.models = fetch_models(http, acc, &s).await?;
    Ok(s)
}

async fn fetch_models(http: &reqwest::Client, acc: &Account, s: &Session) -> Result<Vec<Model>, ProviderError> {
    let reqid = (rand_u32() % 90_000 + 10_000).to_string();
    let mut query = vec![("rpcids", USER_STATUS_RPC.to_string()), ("hl", s.language.clone()), ("_reqid", reqid), ("rt", "c".into()), ("source-path", acc.source_path())];
    if !s.build_label.is_empty() {
        query.push(("bl", s.build_label.clone()));
    }
    if !s.session_id.is_empty() {
        query.push(("f.sid", s.session_id.clone()));
    }
    let mut header = vec![Value::Null; 17];
    header[0] = json!(1);
    header[8] = json!([4, 5, 6, 8]);
    header[16] = json!(s.generation_id);
    let form = [("at", s.at.as_str()), ("f.req", r#"[[["otAQ7b","[]",null,"generic"]]]"#)];
    let resp = http
        .post(acc.url("/_/BardChatUi/data/batchexecute"))
        .query(&query)
        .form(&form)
        .header("Origin", "https://gemini.google.com")
        .header("Referer", "https://gemini.google.com/")
        .header("User-Agent", UA)
        .header("X-Same-Domain", "1")
        .header("Cookie", &s.cookie)
        .header(MODEL_HEADER, Value::Array(header).to_string())
        .header("x-goog-ext-73010989-jspb", "[0]")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| net_err("Gemini model list request failed", e))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.map_err(|e| net_err("could not read the Gemini model list", e))?;
    if status != 200 {
        return Err(ProviderError::from_status(status, None, "Gemini model list failed"));
    }
    parse_models(&body).map_err(|e| ProviderError::new(ErrorKind::Auth, e))
}

fn rand_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    u32::from_le_bytes(b)
}

/// The account's session: kept, resumed from disk, or set up (with a cookie
/// rotation when the configured cookies are refused).
async fn session(http: &reqwest::Client, acc: &Account, fresh: bool) -> Result<Session, ProviderError> {
    let mut sessions = SESSIONS.lock().await;
    if !fresh {
        if let Some(s) = sessions.get(&acc.key).filter(|s| s.made.elapsed() < SESSION_MAX_AGE) {
            return Ok(s.clone());
        }
    }
    // Start from the newest cookies known for this configured cookie.
    let start = sessions.get(&acc.key).map(|s| s.cookie.clone()).or_else(|| load_saved(&acc.key)).unwrap_or_else(|| acc.configured.clone());
    let mut last_err = None;
    for cookie in [start.clone(), acc.configured.clone()] {
        if last_err.is_some() && cookie == start {
            continue;
        }
        match open_session(http, acc, &cookie).await {
            Ok(s) => {
                save_live(&acc.key, &s.cookie);
                sessions.insert(acc.key.clone(), s.clone());
                return Ok(s);
            }
            Err(e) if e.kind == ErrorKind::Auth => {
                // A renewed __Secure-1PSIDTS often brings the session back.
                if let Some(rotated) = rotate_cookies(http, &cookie).await.filter(|r| *r != cookie) {
                    if let Ok(s) = open_session(http, acc, &rotated).await {
                        save_live(&acc.key, &s.cookie);
                        sessions.insert(acc.key.clone(), s.clone());
                        return Ok(s);
                    }
                }
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
        if start == acc.configured {
            break;
        }
    }
    sessions.remove(&acc.key);
    Err(last_err.unwrap_or_else(|| ProviderError::new(ErrorKind::Auth, "Gemini Web session could not be set up")))
}

/// Keep the cookies Google set on an answer, while that session is the live one.
async fn adopt_cookies(acc: &Account, sent: &str, cookies: &[SetCookie]) {
    if cookies.is_empty() {
        return;
    }
    let mut sessions = SESSIONS.lock().await;
    let Some(s) = sessions.get_mut(&acc.key) else { return };
    if cookie_value(&s.cookie, "__Secure-1PSID") != cookie_value(sent, "__Secure-1PSID") {
        return;
    }
    let (header, changed) = apply_set_cookies(&s.cookie, cookies);
    if changed {
        s.cookie = header;
        save_live(&acc.key, &s.cookie);
    }
}

/// The models of the account behind `rt` (the list in Settings → Providers).
pub async fn list_models(http: &reqwest::Client, rt: &ResolvedModelRuntime) -> Result<Vec<String>, String> {
    let acc = Account::from_runtime(rt).map_err(|e| e.message)?;
    let http = client_for(http, rt.proxy.as_deref()).map_err(|e| e.message)?;
    let s = session(&http, &acc, false).await.map_err(|e| e.message)?;
    Ok(s.models.iter().map(|m| m.id.clone()).collect())
}

// ------------------------------------------------------------------ uploads

/// Upload a file through content-push; returns its id for the request.
async fn upload(http: &reqwest::Client, s: &Session, name: &str, mime: &str, data: Vec<u8>) -> Result<String, ProviderError> {
    let base = |req: reqwest::RequestBuilder| {
        req.header("Accept", "*/*")
            .header("Authorization", UPLOAD_AUTH)
            .header("Origin", "https://gemini.google.com")
            .header("Referer", "https://gemini.google.com/")
            .header("Push-ID", &s.push_id)
            .header("X-Goog-Upload-Header-Content-Length", data.len().to_string())
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Tenant-Id", "bard-storage")
            .header("User-Agent", UA)
            .header("Cookie", &s.cookie)
            .timeout(Duration::from_secs(120))
    };
    let fail = |what: &str, e: reqwest::Error| net_err(&format!("image upload ({what})"), e);
    let start = base(http.post(UPLOAD_URL))
        .header("Content-Type", "application/x-www-form-urlencoded;charset=UTF-8")
        .header("X-Goog-Upload-Command", "start")
        .header("Size", data.len().to_string())
        .body(format!("File name: {name}"))
        .send()
        .await
        .map_err(|e| fail("start", e))?;
    if !start.status().is_success() {
        return Err(ProviderError::from_status(start.status().as_u16(), None, "image upload was refused"));
    }
    let url = start.headers().get("x-goog-upload-url").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ok_host = reqwest::Url::parse(&url).ok().is_some_and(|u| u.scheme() == "https" && u.host_str() == Some("content-push.googleapis.com"));
    if !ok_host {
        return Err(ProviderError::new(ErrorKind::Other, "image upload: Gemini returned no usable upload URL"));
    }
    let done = base(http.post(&url))
        .header("Content-Type", mime)
        .header("X-Goog-Upload-Command", "upload, finalize")
        .header("X-Goog-Upload-Offset", "0")
        .header("Size", data.len().to_string())
        .body(data)
        .send()
        .await
        .map_err(|e| fail("send", e))?;
    if !done.status().is_success() {
        return Err(ProviderError::from_status(done.status().as_u16(), None, "image upload failed"));
    }
    let id = done.text().await.map_err(|e| fail("finish", e))?.trim().to_string();
    if id.is_empty() {
        return Err(ProviderError::new(ErrorKind::Other, "image upload returned no file id"));
    }
    Ok(id)
}

// ------------------------------------------------------------------ replies

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    pub reasoning: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    /// Images in the answer: generated ones first, then linked ones.
    pub images: Vec<Image>,
    /// The conversation id Gemini gave this turn.
    pub conversation_id: String,
    pub canvases: Vec<Canvas>,
    pub audios: Vec<Audio>,
    pub videos: Vec<Video>,
}

/// An image in an answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Image {
    pub url: String,
    pub mime: String,
    pub title: String,
    pub width: i64,
    pub height: i64,
    /// Made by Gemini (rather than a web image it linked).
    pub generated: bool,
    /// The downloaded picture (base64), when asked for.
    pub b64: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReplyError {
    /// A BardErrorInfo block (session, rate limit, bot check…).
    Bard(String),
    /// A status instead of an answer; 3 (invalid argument) is what a prompt
    /// that is too long gets.
    Rejected(i64),
    Unparsable(String),
}

/// Estimated tokens from which on a prompt may be too long for some account.
const LONG_PROMPT: i64 = 30_000;

impl ReplyError {
    /// `prompt`: its size in tokens. Only a long one is refused for its length:
    /// then the conversation is shortened, which would not help a short one.
    fn to_provider(&self, prompt: i64) -> ProviderError {
        match self {
            ReplyError::Bard(m) => ProviderError::new(ErrorKind::Server, m.clone()),
            ReplyError::Rejected(3) if prompt > LONG_PROMPT => ProviderError::new(ErrorKind::Overflow, "Gemini Web rejected the request (status 3): the prompt is probably too long for this account."),
            ReplyError::Rejected(3) => ProviderError::new(ErrorKind::BadRequest, "Gemini Web rejected the request (status 3, invalid argument)."),
            ReplyError::Rejected(c) => ProviderError::new(ErrorKind::Server, format!("Gemini Web rejected the request (status {c})")),
            ReplyError::Unparsable(m) => ProviderError::new(ErrorKind::Server, m.clone()),
        }
    }
}

/// What one decoded frame says.
#[derive(Debug, Default)]
struct FrameInfo {
    finished: bool,
    error: Option<String>,
    rejected: Option<i64>,
    text: Option<String>,
    label: Option<String>,
    usage: Option<(i64, i64)>,
    images: Vec<Image>,
    conversation_id: Option<String>,
    canvases: Vec<Canvas>,
    audios: Vec<Audio>,
    videos: Vec<Video>,
}

fn image_url_re() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)(?:https?:)?//[^\s"'<>\\]+|(?:[a-z0-9.-]+\.)?googleusercontent\.com/[^\s"'<>\\]+"#).unwrap());
    &RE
}

/// A cleaned image URL, or `None` when it does not look like an image.
pub fn normalize_image_url(raw: &str) -> Option<String> {
    let mut u = raw.trim().replace("&amp;", "&").trim_end_matches(['.', ',', ')', ';', ']']).to_string();
    if u.starts_with("//") {
        u = format!("https:{u}");
    }
    let lower = u.to_ascii_lowercase();
    let first = lower.split('/').next().unwrap_or("");
    if lower.starts_with("googleusercontent.com/") || first.ends_with(".googleusercontent.com") {
        u = format!("https://{u}");
    }
    let mut url = reqwest::Url::parse(&u).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".svg") || host.contains("fonts.gstatic.com") || host == "googleusercontent.com" {
        return None;
    }
    let image_ext = [".png", ".jpg", ".jpeg", ".webp", ".gif"].iter().any(|e| path.ends_with(e));
    if !host.ends_with(".googleusercontent.com") && !image_ext {
        return None;
    }
    if host.contains("googleusercontent.com") {
        let _ = url.set_scheme("https");
    }
    Some(url.to_string())
}

fn mime_from_url(url: &str) -> String {
    let p = url.split('?').next().unwrap_or("").to_ascii_lowercase();
    if p.ends_with(".jpg") || p.ends_with(".jpeg") {
        "image/jpeg"
    } else if p.ends_with(".webp") {
        "image/webp"
    } else if p.ends_with(".gif") {
        "image/gif"
    } else if p.ends_with(".png") {
        "image/png"
    } else {
        ""
    }
    .to_string()
}

/// Every image URL mentioned anywhere in a payload.
fn collect_images(v: &Value, out: &mut Vec<Image>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| collect_images(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_images(x, out)),
        Value::String(s) => {
            for m in image_url_re().find_iter(s) {
                if let Some(url) = normalize_image_url(m.as_str()) {
                    if !out.iter().any(|i| i.url == url) {
                        out.push(Image { mime: mime_from_url(&url), url, ..Default::default() });
                    }
                }
            }
        }
        _ => {}
    }
}

/// Generated images: candidate[12][7][0][i][0][3] = [_, _, file name, URL, …
/// MIME, [width, height] …].
fn generated_images(candidate: &Value) -> Vec<Image> {
    let mut out = Vec::new();
    for node in candidate.get(12).and_then(|m| m.get(7)).and_then(|g| g.get(0)).and_then(Value::as_array).into_iter().flatten() {
        let Some(meta) = node.get(0).and_then(|w| w.get(3)).and_then(Value::as_array) else { continue };
        let Some(url) = meta.get(3).and_then(Value::as_str).and_then(normalize_image_url) else { continue };
        let mut img = Image { url, mime: "image/png".into(), generated: true, ..Default::default() };
        if let Some(t) = meta.get(2).and_then(Value::as_str) {
            img.title = t.to_string();
        }
        for f in meta {
            match f {
                Value::String(m) if m.starts_with("image/") => img.mime = m.clone(),
                Value::Array(d) if d.len() >= 2 && d[0].is_number() && d[1].is_number() => {
                    img.width = int(&d[0]).unwrap_or(0);
                    img.height = int(&d[1]).unwrap_or(0);
                }
                _ => {}
            }
        }
        out.push(img);
    }
    out
}

/// Origins of configured non-Google bases (a test server): their media
/// links are trusted like Google's.
static EXTRA_ORIGINS: LazyLock<std::sync::RwLock<Vec<String>>> = LazyLock::new(Default::default);

fn allow_origin(base: &str) {
    if let Ok(u) = reqwest::Url::parse(base) {
        let o = u.origin().ascii_serialization();
        let mut g = EXTRA_ORIGINS.write().unwrap();
        if !g.contains(&o) {
            g.push(o);
        }
    }
}

/// Whether generated media may be fetched from `u` with the cookies.
pub fn media_url_ok(u: &reqwest::Url) -> bool {
    (u.scheme() == "https" && u.username().is_empty() && u.password().is_none() && u.host_str().is_some_and(trusted_media_host))
        || EXTRA_ORIGINS.read().unwrap().contains(&u.origin().ascii_serialization())
}

/// Whether `host` is Google's (image downloads may only go there).
pub fn trusted_media_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    h == "google.com" || h.ends_with(".google.com") || h == "googleusercontent.com" || h.ends_with(".googleusercontent.com")
}

/// `url` with the 2048 px size suffix Gemini's image links accept.
pub fn sized_image_url(url: &str) -> Result<reqwest::Url, String> {
    let mut u = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    let last = u.path_segments().and_then(|mut s| s.next_back().map(str::to_string)).unwrap_or_default();
    if !last.contains("=s") && !last.contains("=w") {
        let path = format!("{}=s2048", u.path().trim_end_matches('/'));
        u.set_path(&path);
    }
    Ok(u)
}

/// GET a generated file with the cookies, following redirects by hand so
/// the cookies only ever go to Google's hosts. `accept` checks the type.
async fn fetch_media(http: &reqwest::Client, url: reqwest::Url, cookie: &str, limit: usize, accept: fn(&str) -> bool, timeout: Duration) -> Result<(Vec<u8>, String), String> {
    if !media_url_ok(&url) {
        return Err("refusing a download from an untrusted host".into());
    }
    let mut current = url;
    for _ in 0..10 {
        let resp = http
            .get(current.clone())
            .header("User-Agent", UA)
            .header("Referer", "https://gemini.google.com/")
            .header("Cookie", cookie)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().is_redirection() {
            let loc = resp.headers().get("location").and_then(|v| v.to_str().ok()).ok_or("redirect without a location")?;
            let next = current.join(loc).map_err(|e| e.to_string())?;
            if !media_url_ok(&next) {
                return Err("refusing a redirect to an untrusted host".into());
            }
            current = next;
            continue;
        }
        let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").split(';').next().unwrap_or("").trim().to_string();
        if !resp.status().is_success() {
            return Err(format!("download returned HTTP {}", resp.status().as_u16()));
        }
        if !accept(&ct) {
            return Err("download returned something else instead of the file".into());
        }
        if resp.content_length().is_some_and(|n| n as usize > limit) {
            return Err(format!("the file exceeds the {limit} byte limit"));
        }
        let mut stream = resp.bytes_stream();
        let mut data = Vec::new();
        while let Some(chunk) = stream.next().await {
            data.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
            if data.len() > limit {
                return Err(format!("the file exceeds the {limit} byte limit"));
            }
        }
        return Ok((data, ct));
    }
    Err("too many redirects".into())
}

/// What Google says instead of an answer. It stands in one place of a frame
/// without a payload: the words of an answer may name a "BardErrorInfo" too.
fn bard_error(item: &Value) -> Option<String> {
    fn walk(v: &Value, codes: &mut Vec<i64>) -> bool {
        match v {
            Value::Array(a) => {
                let mut hit = false;
                for c in a {
                    hit |= walk(c, codes);
                }
                hit
            }
            Value::String(s) => s.contains("BardErrorInfo"),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    codes.push(i);
                }
                false
            }
            _ => false,
        }
    }
    let mut codes = Vec::new();
    if at(item, 2).as_str().is_some_and(|p| !p.is_empty()) || !walk(at(item, 5), &mut codes) {
        return None;
    }
    Some(if codes.is_empty() {
        "Gemini Web returned an error block (BardErrorInfo).".into()
    } else {
        format!("Gemini Web returned an error (BardErrorInfo code {codes:?}): usually an expired session, a rate limit, a too long conversation or a bot check.")
    })
}

fn find_usage(v: &Value) -> Option<&Map<String, Value>> {
    match v {
        Value::Object(m) => m.get("usageMetadata").and_then(Value::as_object).or_else(|| m.values().find_map(find_usage)),
        Value::Array(a) => a.iter().find_map(find_usage),
        _ => None,
    }
}

/// Inspect one line of a StreamGenerate body.
fn inspect_line(line: &str, info: &mut FrameInfo) {
    let line = line.trim();
    let line = line.strip_prefix(")]}'").unwrap_or(line).trim();
    if !line.starts_with('[') {
        return;
    }
    let Ok(Value::Array(root)) = serde_json::from_str::<Value>(line) else { return };
    for item in &root {
        let Some(arr) = item.as_array().filter(|a| !a.is_empty()) else { continue };
        if arr[0].as_str() == Some("e") {
            info.finished = true;
            continue;
        }
        if let Some(e) = bard_error(item) {
            info.error = Some(e);
            continue;
        }
        if arr[0].as_str() == Some("wrb.fr") && at(item, 2).is_null() {
            if let Some(code) = at(item, 5).as_array().and_then(|s| s.first()).and_then(int).filter(|c| *c > 0) {
                info.rejected = Some(code);
            }
            continue;
        }
        let Some(payload) = at(item, 2).as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) else { continue };
        let Some(p) = payload.as_array() else { continue };
        collect_images(&payload, &mut info.images);
        if let Some(cid) = p.get(1).and_then(|c| c.as_str().map(str::to_string).or_else(|| c.get(0).and_then(Value::as_str).map(str::to_string))).filter(|c| c.starts_with("c_")) {
            info.conversation_id = Some(cid);
        }
        for (ci, cand) in p.get(4).and_then(Value::as_array).into_iter().flatten().enumerate() {
            for img in generated_images(cand) {
                info.images.retain(|i| i.url != img.url);
                info.images.push(img);
            }
            for a in extract_audio(cand) {
                if !info.audios.iter().any(|x| x.url == a.url) {
                    info.audios.push(a);
                }
            }
            for v in extract_videos(cand) {
                if !info.videos.iter().any(|x| x.url == v.url) {
                    info.videos.push(v);
                }
            }
            if ci == 0 {
                let c = extract_canvases(cand);
                if !c.is_empty() {
                    info.canvases = c;
                }
            }
        }
        if let Some(u) = find_usage(&payload) {
            let n = |k: &str| u.get(k).and_then(int).unwrap_or(0);
            info.usage = Some((n("promptTokenCount"), n("candidatesTokenCount")));
        }
        // Newer frames: {"7": ["text", …, …, …, …, ["thinking label"]]}.
        if p.len() > 2 {
            if let Some(parts) = p[2].get("7").and_then(Value::as_array) {
                let reply = parts.first().and_then(Value::as_str).unwrap_or("");
                if !reply.is_empty() && p.len() < 5 {
                    info.text = Some(reply.to_string());
                } else if reply.is_empty() {
                    if let Some(label) = parts.get(5).and_then(|l| l.get(0)).and_then(Value::as_str).map(str::trim).filter(|l| !l.is_empty()) {
                        info.label = Some(label.to_string());
                    }
                }
            }
        }
        // Classic frames: candidates at [4], text at [4][0][1][0].
        if let Some(text) = p.get(4).and_then(|c| c.get(0)).and_then(|c| c.get(1)).and_then(|c| c.get(0)).and_then(Value::as_str) {
            info.text = Some(text.to_string());
        }
    }
}

/// Parse a whole StreamGenerate body.
pub fn parse_reply(body: &str) -> Result<Reply, ReplyError> {
    let mut info = FrameInfo::default();
    let mut text = None;
    let mut labels: Vec<String> = Vec::new();
    let mut usage = None;
    let mut rejected = None;
    let mut images: Vec<Image> = Vec::new();
    let mut conversation_id = String::new();
    let mut canvases: Vec<Canvas> = Vec::new();
    let mut audios: Vec<Audio> = Vec::new();
    let mut videos: Vec<Video> = Vec::new();
    for line in body.lines() {
        let mut f = FrameInfo::default();
        inspect_line(line, &mut f);
        if let Some(e) = f.error {
            return Err(ReplyError::Bard(e));
        }
        if f.text.is_some() {
            text = f.text;
        }
        if let Some(l) = f.label {
            if labels.last() != Some(&l) {
                labels.push(l);
            }
        }
        usage = f.usage.or(usage);
        rejected = f.rejected.or(rejected);
        info.finished |= f.finished;
        if let Some(c) = f.conversation_id {
            conversation_id = c;
        }
        for img in f.images {
            match images.iter_mut().find(|i| i.url == img.url) {
                Some(slot) if img.generated => *slot = img,
                Some(_) => {}
                None => images.push(img),
            }
        }
        // The last frame that carried canvases wins (final frames drop them).
        if !f.canvases.is_empty() {
            canvases = f.canvases;
        }
        for a in f.audios {
            if !audios.iter().any(|x| x.url == a.url) {
                audios.push(a);
            }
        }
        for v in f.videos {
            if !videos.iter().any(|x| x.url == v.url) {
                videos.push(v);
            }
        }
    }
    // Generated images first.
    images.sort_by_key(|i| !i.generated);
    let has_media = !images.is_empty() || !videos.is_empty() || !audios.is_empty();
    let Some(raw) = text.or_else(|| has_media.then(String::new)) else {
        if let Some(code) = rejected {
            return Err(ReplyError::Rejected(code));
        }
        let sample: String = body.chars().take(300).collect();
        return Err(ReplyError::Unparsable(format!("Gemini Web sent no answer ({sample})")));
    };
    for c in &mut canvases {
        c.content = strip_citations(&c.content);
    }
    let (marker_reasoning, clean) = split_thinking(&render_canvas_placeholders(&strip_citations(&raw), &canvases));
    let reasoning = if labels.is_empty() { marker_reasoning } else { labels.join("\n") };
    let (prompt_tokens, completion_tokens) = usage.unwrap_or((0, 0));
    Ok(Reply { text: clean, reasoning, prompt_tokens, completion_tokens, images, conversation_id, canvases, audios, videos })
}

/// The `<ctrl94>thought … <ctrl95>` block some replies still inline.
fn split_thinking(raw: &str) -> (String, String) {
    let Some((start, len)) = ["<ctrl94>thought", "<ctrl94>"].iter().find_map(|m| raw.find(m).map(|i| (i, m.len()))) else {
        return (String::new(), raw.to_string());
    };
    let rest = &raw[start + len..];
    match rest.find("<ctrl95>") {
        Some(end) => (rest[..end].trim().to_string(), format!("{}{}", &raw[..start], &rest[end + "<ctrl95>".len()..]).trim().to_string()),
        None => (rest.trim().to_string(), raw[..start].trim().to_string()),
    }
}

/// Unwrap "[https://x](https://x)" auto-links Gemini Web adds around bare URLs.
pub fn strip_auto_links(text: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(^|[^!])\[(https?:(?:\\?/){2}[^\s\]\["]+)\]\((https?:(?:\\?/){2}[^\s)"]+)\)"#).unwrap());
    if !text.contains("](http") {
        return text.to_string();
    }
    LINK.replace_all(text, |c: &regex::Captures| {
        let norm = |s: &str| s.replace("\\/", "/").trim_end_matches('/').to_string();
        if norm(&c[2]) == norm(&c[3]) {
            format!("{}{}", &c[1], &c[2])
        } else {
            c[0].to_string()
        }
    })
    .into_owned()
}

/// Drop "[cite: 1, 2]" / "[cite_start]" markers and "?code_reference…"
/// suffixes on code fences that the web app leaks into text.
pub fn strip_citations(text: &str) -> String {
    static CITE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ ]?\[cite:[ \t]*\d+(?:[ \t]*,[ \t]*\d+)*\]|\[cite_start\]").unwrap());
    static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^([ \t]*```[^\s?]*)\?(?:code_reference|code_stdout)(?:&[A-Za-z0-9_.=&%~-]*)?[ \t]*$").unwrap());
    let text = strip_auto_links(text);
    if !text.contains("[cite") && !text.contains("?code_") {
        return text;
    }
    let text = CITE.replace_all(&text, "");
    FENCE.replace_all(&text, "$1").into_owned()
}

fn is_error_reply(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && ERROR_REPLIES.iter().any(|r| r.eq_ignore_ascii_case(t))
}

// ------------------------------------------------------------------ prompt and tool bridge

pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") | Some("input_text") => p.get("text").and_then(Value::as_str).map(str::to_string),
                Some("image_url") => Some("[image attached]".to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The conversation as one prompt ("System: … / User: … / Model: …"), with
/// earlier tool calls and results written the way the bridge prompt names them.
pub fn conversation_prompt(system_prompt: &str, messages: &[Value]) -> String {
    let mut out = String::new();
    if !system_prompt.trim().is_empty() {
        out.push_str(&format!("System: {}\n\n", system_prompt.trim()));
    }
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let mut text = content_text(m.get("content").unwrap_or(&Value::Null));
        match role {
            "assistant" => {
                for tc in m.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                    let f = tc.get("function").unwrap_or(&Value::Null);
                    let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = f.get("arguments").map(|a| a.as_str().map(str::to_string).unwrap_or_else(|| a.to_string())).unwrap_or_default();
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(&format!("[Call Tool: {name} with ID {id} and Input: {args}]"));
                }
                out.push_str(&format!("Model: {text}\n"));
            }
            "tool" => {
                let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("User: [Tool Result for ID {id}]: {text}\n"));
            }
            "system" => out.push_str(&format!("System: {text}\n")),
            _ => out.push_str(&format!("User: {text}\n")),
        }
    }
    out.trim().to_string()
}

/// A note the app has put behind somebody's message, in the user's role. (What
/// begins a turn, a report or a scheduled job too, has its time in front.)
fn is_note(m: &Value) -> bool {
    m.get("content").and_then(Value::as_str).is_some_and(crate::context::automatic)
}

/// What the newest message says that is no such note.
fn latest_words(messages: &[Value]) -> String {
    messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("user") && !is_note(m)).map(|m| content_text(m.get("content").unwrap_or(&Value::Null))).unwrap_or_default()
}

/// Images for upload: those of the newest message that has any since the last
/// answer. An answer that only a note stands behind was not the last one: the app
/// has sent it back (a check failed), and the work on the picture goes on.
fn latest_images(messages: &[Value]) -> Vec<(String, Vec<u8>)> {
    let mut asked = false;
    for m in messages.iter().rev() {
        match m.get("role").and_then(Value::as_str) {
            Some("user") => {
                let found = images_of(m);
                if !found.is_empty() {
                    return found;
                }
                asked |= !is_note(m);
            }
            Some("assistant") if asked && m.get("tool_calls").and_then(Value::as_array).is_none_or(Vec::is_empty) => break,
            _ => {}
        }
    }
    Vec::new()
}

/// Images (data URLs) in a message.
fn images_of(m: &Value) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for part in m.get("content").and_then(Value::as_array).into_iter().flatten() {
        let url = part.get("image_url").and_then(|u| u.get("url").or(Some(u))).and_then(Value::as_str).unwrap_or("");
        let Some(rest) = url.strip_prefix("data:") else { continue };
        let Some((meta, data)) = rest.split_once(',') else { continue };
        if !meta.contains(";base64") {
            continue;
        }
        let mime = meta.trim_end_matches(";base64").to_string();
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.trim()) {
            out.push((if mime.is_empty() { "image/png".into() } else { mime }, bytes));
        }
        if out.len() >= MAX_UPLOADS {
            break;
        }
    }
    out
}

/// The prompt that asks for the agent's next message as bridge JSON. Written
/// in the third person: Gemini Web refuses prompts that say it has tools.
pub fn bridge_prompt(tools: &[Value], conversation: &str) -> String {
    let mut b = String::new();
    b.push_str("Task: write the next message of a software agent, as JSON only.\n\n");
    b.push_str("The agent is a program running on the user's own computer. The program, not you, executes the functions listed below and sends their results back. ");
    b.push_str("Your only job is to read the function list and the conversation, then write the agent's next message as ONE JSON object. You are not asked to run anything yourself.\n\n");
    b.push_str("Output exactly one of these shapes inside a single ```json code fence, with no text outside the fence:\n");
    b.push_str("{\"tool_calls\":[{\"name\":\"<function_name>\",\"arguments\":{\"<parameter>\":<value>}}]}\n");
    b.push_str("{\"content\":\"<reply text to show the user>\"}\n");
    b.push_str("\nRules:\n");
    b.push_str("- Choose \"tool_calls\" when calling one or more of the functions would help with the latest user message or continue the task; otherwise choose \"content\".\n");
    b.push_str("- Use only function names listed below.\n");
    b.push_str("- arguments must be a JSON object that sets every required parameter of the function's parameters schema.\n");
    b.push_str("- Escape newlines and double quotes inside JSON strings as \\n and \\\".\n");
    b.push_str("- Earlier calls appear in the conversation as [Call Tool: ...] and their results as [Tool Result for ID ...]; use those results instead of repeating a call.\n");
    b.push_str("\nFunctions available to the agent:\n");
    for t in tools {
        let f = t.get("function").unwrap_or(t);
        let name = f.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        b.push_str("- name: ");
        b.push_str(name);
        if let Some(d) = f.get("description").and_then(Value::as_str).map(str::trim).filter(|d| !d.is_empty()) {
            b.push_str(" | description: ");
            b.push_str(d);
        }
        if let Some(p) = f.get("parameters").filter(|p| !p.is_null()) {
            b.push_str(" | parameters: ");
            b.push_str(&p.to_string());
        }
        b.push('\n');
    }
    b.push_str("\nConversation so far:\n");
    b.push_str(conversation);
    b.push_str("\n\n(End of conversation.) Write the agent's next message now, as one JSON object in one of the shapes above, inside a single ```json code fence and nothing else.");
    b
}

pub fn strip_code_fence(text: &str) -> String {
    let t = text.trim();
    let Some(rest) = t.strip_prefix("```") else { return t.to_string() };
    let rest = rest.strip_prefix("json").or_else(|| rest.strip_prefix("JSON")).unwrap_or(rest).trim();
    match rest.rfind("```") {
        Some(i) => rest[..i].trim().to_string(),
        None => rest.to_string(),
    }
}

/// The first balanced `{…}` in `text`.
pub fn first_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let (mut depth, mut in_str, mut esc) = (0i32, false, false);
    for (i, ch) in text[start..].char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..start + i + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Repair JSON strings models often write invalidly: raw control characters
/// and backslashes before characters that cannot follow one.
fn escape_string_controls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + 16);
    let (mut in_str, mut esc) = (false, false);
    let valid_escape = |i: usize| -> bool {
        match bytes.get(i) {
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => true,
            Some(b'u') => bytes.get(i + 1..i + 5).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)),
            _ => false,
        }
    };
    for (i, ch) in text.char_indices() {
        if !in_str {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
            continue;
        }
        if esc {
            esc = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' if !valid_escape(i + 1) => out.push_str("\\\\"),
            '\\' => {
                esc = true;
                out.push(ch);
            }
            '"' => {
                in_str = false;
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub fn parse_lenient(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok().or_else(|| serde_json::from_str(&escape_string_controls(text)).ok())
}

/// What a reply through the bridge holds.
enum Found {
    /// An object with `tool_calls` or `content`.
    Message(Value),
    /// Something meant as a call that cannot be read for certain.
    Unclear,
    /// Neither: the reply is the answer as it stands, also when it is JSON.
    Words,
}

const ARGUMENTS: [&str; 4] = ["arguments", "args", "parameters", "input"];

/// The function a call names, and its arguments.
fn call_parts(tc: &Value) -> (String, Option<&Value>) {
    let f = tc.get("function").filter(|f| f.is_object());
    let name = ["name", "tool", "function"].iter().find_map(|k| tc.get(*k).and_then(Value::as_str)).or_else(|| f.and_then(|f| f.get("name")).and_then(Value::as_str)).unwrap_or("").trim().to_string();
    let args = ARGUMENTS.iter().find_map(|k| tc.get(*k)).or_else(|| f.and_then(|f| ARGUMENTS.iter().find_map(|k| f.get(*k))));
    (name, args)
}

/// A call without the wrapper: the name of a listed function, its arguments and
/// nothing else.
fn is_call(v: &Value, known: &HashMap<String, Value>) -> bool {
    const PLAIN: [&str; 7] = ["name", "tool", "function", "id", "call_id", "type", "index"];
    let (name, args) = call_parts(v);
    let plain = |o: &Value| o.as_object().is_none_or(|o| o.keys().all(|k| PLAIN.contains(&k.as_str()) || ARGUMENTS.contains(&k.as_str())));
    known.contains_key(&name) && args.is_some_and(|a| a.is_object() || a.is_string()) && plain(v) && v.get("function").is_none_or(plain)
}

/// Meant as a call but not written as one: with more in it than a call has, with
/// the arguments beside the name, or the arguments alone. (With a description it
/// is the function itself, which the user may have asked about.)
fn resembles_call(v: &Value, known: &HashMap<String, Value>) -> bool {
    let (name, args) = call_parts(v);
    // `least`: where a schema that requires enough to tell it by has an entry.
    let complete = |schema: &Value, least: &str| schema.pointer(least).is_some() && missing_required(schema, v, "").is_none();
    match (known.get(&name), args) {
        (Some(_), Some(a)) => (a.is_object() || a.is_string()) && v.get("function").unwrap_or(v).get("description").is_none(),
        (Some(schema), None) => complete(schema, "/required/0"),
        (None, _) => name.is_empty() && v.get("content").is_some() && known.values().any(|s| complete(s, "/required/1")),
    }
}

/// The same question for text that cannot be read as JSON.
fn meant_as_call(text: &str, known: &HashMap<String, Value>) -> bool {
    static WRAPPER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\b(?:tool_calls?|function_call)["']?\s*:"#).unwrap());
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\b(?:name|tool|function)["']?\s*:\s*["']([^"']+)["']"#).unwrap());
    static ARGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\b(?:arguments|args|parameters|input)["']?\s*:"#).unwrap());
    WRAPPER.is_match(text) || (ARGS.is_match(text) && NAME.captures_iter(text).any(|c| known.contains_key(c[1].trim())))
}

/// `text`, which begins with a brace, up to where it closes, with the closing
/// brackets a model has left out, and how much of `text` that is. `None` when it
/// broke off inside the arguments of a call: half a file would be written.
fn close_brackets(text: &str) -> Option<(String, usize)> {
    let text = text.trim_end().trim_end_matches('`').trim_end();
    let mut out = String::with_capacity(text.len() + 4);
    let (mut open, mut in_str, mut esc) = (Vec::new(), false, false);
    for (i, ch) in text.char_indices() {
        if in_str {
            in_str = esc || ch != '"';
            esc = ch == '\\' && !esc;
            out.push(ch);
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => open.push('}'),
            '[' => open.push(']'),
            '}' | ']' => {
                let at = open.iter().rposition(|c| *c == ch)?;
                out.extend(open.drain(at + 1..).rev());
                open.pop();
            }
            _ => {}
        }
        out.push(ch);
        if open.is_empty() {
            return Some((out, i + ch.len_utf8()));
        }
    }
    // Only what stands around the arguments may still be open here.
    let head = text[1..].trim_start();
    let (most, ends) = if head.starts_with("\"tool_calls\"") {
        (3, "}]")
    } else if head.starts_with("\"content\"") {
        (1, "}]\"")
    } else {
        (1, "}]")
    };
    if in_str || open.len() > most || !text.ends_with(|c: char| ends.contains(c)) {
        return None;
    }
    out.extend(open.iter().rev());
    Some((out, text.len()))
}

/// What a value of the reply is. Nothing is looked for deeper inside: a
/// `content` there is the text of a file, or part of JSON the user asked for.
fn read_message(v: Value, known: &HashMap<String, Value>) -> Found {
    if is_call(&v, known) {
        return Found::Message(json!({ "tool_calls": [v] }));
    }
    let list = v.as_array().map(Vec::as_slice).unwrap_or_default();
    if !list.is_empty() && list.iter().all(|c| is_call(c, known)) {
        return Found::Message(json!({ "tool_calls": v }));
    }
    // {"response": {"tool_calls": …}}, {"tool_call": {…}}
    let inner = match &v {
        Value::Object(o) if o.len() == 1 => o.iter().next().map(|(k, i)| (k.as_str(), i)),
        Value::Array(a) if a.len() == 1 => Some(("", &a[0])),
        _ => None,
    };
    if let Some((key, i)) = inner {
        if i.get("tool_calls").is_some() || (matches!(key, "tool_call" | "tool_calls" | "function_call") && is_call(i, known)) {
            return read_message(i.clone(), known);
        }
    }
    let calls = v.get("tool_calls");
    let some = calls.and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    let odd = calls.is_some_and(|c| !c.is_null() && !c.is_array());
    let says = v.get("content").is_some_and(|c| !c.is_null() && c.as_str() != Some(""));
    let meant = resembles_call(&v, known) || list.iter().any(|c| resembles_call(c, known)) || inner.is_some_and(|(_, i)| is_call(i, known));
    if !some && (odd || meant || (calls.is_some() && !says)) {
        return Found::Unclear;
    }
    if some || says {
        Found::Message(v)
    } else {
        Found::Words
    }
}

/// The agent's message in a reply, also with words around it.
fn find_message(text: &str, known: &HashMap<String, Value>) -> Found {
    if let Some(v) = parse_lenient(text) {
        return read_message(v, known);
    }
    // Calls without the wrapper, one behind the other.
    let mut calls: Vec<Value> = Vec::new();
    let mut from = 0;
    while let Some(off) = text[from..].find('{') {
        let start = from + off;
        let rest = &text[start..];
        if rest[1..].trim_start().starts_with('{') {
            // {{"content": …}}
            from = start + 1;
            continue;
        }
        let whole = first_json_object(rest);
        let read = whole.and_then(|o| Some((parse_lenient(o)?, o.len()))).or_else(|| close_brackets(rest).and_then(|(o, n)| Some((parse_lenient(&o)?, n))));
        let Some((v, n)) = read else {
            if meant_as_call(whole.unwrap_or(rest), known) {
                return Found::Unclear;
            }
            match whole {
                // Code, or a word in braces.
                Some(o) => from = start + o.len(),
                None if rest[1..].trim_start().starts_with('"') => break,
                // A single brace among the words.
                None => from = start + 1,
            }
            continue;
        };
        from = start + n;
        if is_call(&v, known) {
            calls.push(v);
            continue;
        }
        match read_message(v, known) {
            Found::Words => {}
            // An answer behind a call tells what the call will have done.
            Found::Message(m) if !calls.is_empty() && m.get("tool_calls").is_none() => {}
            found => return found,
        }
    }
    if calls.is_empty() {
        Found::Words
    } else if text[from..].chars().all(|c| c.is_whitespace() || "`],}".contains(c)) {
        Found::Message(json!({ "tool_calls": calls }))
    } else {
        // It goes on with words: the call may be an example.
        Found::Unclear
    }
}

fn normalize_arguments(raw: Option<&Value>) -> Result<String, String> {
    let v = match raw {
        None | Some(Value::Null) => return Ok("{}".into()),
        Some(Value::String(s)) if s.trim().is_empty() => return Ok("{}".into()),
        Some(Value::String(s)) => parse_lenient(s.trim()).ok_or("arguments are not valid JSON")?,
        Some(v) => v.clone(),
    };
    if !v.is_object() {
        return Err("arguments must be a JSON object".into());
    }
    Ok(v.to_string())
}

fn missing_required(schema: &Value, value: &Value, path: &str) -> Option<String> {
    let obj = value.as_object()?;
    for key in schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if !obj.contains_key(key) {
            return Some(format!("{path}{key}"));
        }
    }
    for (key, sub) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
        if let Some(v) = obj.get(key) {
            if let Some(m) = missing_required(sub, v, &format!("{path}{key}.")) {
                return Some(m);
            }
        }
    }
    None
}

/// Tool calls and text from a bridge reply. `Err` means the model tried to
/// call a tool but the call cannot be used.
pub fn parse_bridge(text: &str, tools: &[Value]) -> Result<(Vec<ToolCall>, String), String> {
    let text = strip_auto_links(text);
    let cleaned = strip_code_fence(&text);
    if cleaned.is_empty() {
        return Ok((Vec::new(), String::new()));
    }
    let schemas: HashMap<String, Value> = tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function").unwrap_or(t);
            let name = f.get("name").and_then(Value::as_str)?.trim().to_string();
            Some((name, f.get("parameters").cloned().unwrap_or(Value::Null)))
        })
        .collect();
    let payload = match find_message(&cleaned, &schemas) {
        Found::Message(v) => v,
        Found::Words if !Regex::new(r#""tool_calls"\s*:"#).unwrap().is_match(&cleaned) => return Ok((Vec::new(), text.trim().to_string())),
        _ => return Err("the tool call is not valid JSON of the shape asked for; inside JSON strings write a double quote as \\\" and a backslash as \\\\".into()),
    };
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let raw_calls = payload.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut calls = Vec::new();
    for (i, tc) in raw_calls.iter().enumerate() {
        let (name, raw) = call_parts(tc);
        if name.is_empty() || (!schemas.is_empty() && !schemas.contains_key(&name)) {
            continue;
        }
        let args = normalize_arguments(raw).map_err(|e| format!("tool \"{name}\": {e}"))?;
        if let Some(schema) = schemas.get(&name) {
            if let Some(missing) = missing_required(schema, &serde_json::from_str(&args).unwrap_or(Value::Null), "") {
                return Err(format!("tool \"{name}\": missing required argument \"{missing}\""));
            }
        }
        calls.push(ToolCall { id: format!("call_{stamp}_{i}"), name, arguments: args, extra: None });
    }
    if !raw_calls.is_empty() && calls.is_empty() {
        return Err("no tool call named one of the listed functions".into());
    }
    let content = match payload.get("content") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    };
    let content = if content.is_empty() && calls.is_empty() { text.trim().to_string() } else { content };
    Ok((calls, content))
}

/// While a bridge reply streams: the text of `{"content": "…` decoded so far,
/// so the answer shows as it is written. `None` for tool calls (or not yet known).
pub fn partial_bridge_content(text: &str) -> Option<String> {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^\s*(?:```(?:json|JSON)?\s*)?\{\s*"content"\s*:\s*""#).unwrap());
    let m = HEAD.find(text)?;
    let rest = &text[m.end()..];
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => {
                let Some(e) = chars.next() else { break };
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => {}
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if hex.len() < 4 {
                            break;
                        }
                        if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                            out.push(ch);
                        }
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    Some(out)
}

// ------------------------------------------------------------------ the call

/// Sends what is visible of a streaming answer, as deltas.
struct Live {
    tx: Option<mpsc::UnboundedSender<StreamChunk>>,
    shown: String,
    labels: Vec<String>,
}

impl Live {
    fn new(tx: Option<mpsc::UnboundedSender<StreamChunk>>) -> Self {
        Self { tx, shown: String::new(), labels: Vec::new() }
    }

    fn send(&self, c: StreamChunk) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(c);
        }
    }

    fn show(&mut self, visible: &str) {
        if visible == self.shown {
            return;
        }
        if let Some(delta) = visible.strip_prefix(self.shown.as_str()) {
            self.send(StreamChunk::TextDelta(delta.to_string()));
        } else {
            self.send(StreamChunk::Reset);
            self.send(StreamChunk::TextDelta(visible.to_string()));
        }
        self.shown = visible.to_string();
    }

    fn label(&mut self, label: &str) {
        if self.labels.last().map(String::as_str) != Some(label) {
            self.send(StreamChunk::ReasoningDelta(format!("{label}\n")));
            self.labels.push(label.to_string());
        }
    }

    fn reset(&mut self) {
        if !self.shown.is_empty() {
            self.send(StreamChunk::Reset);
            self.shown.clear();
        }
    }
}

/// One StreamGenerate request, read as it streams.
#[allow(clippy::too_many_arguments)]
async fn generate_once(
    http: &reqwest::Client,
    acc: &Account,
    s: &Session,
    model: &Model,
    prompt: &str,
    files: &[(String, String)],
    thinking: i64,
    tool: &Tool,
    bridge: bool,
    live: &mut Live,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<Reply, ProviderError> {
    let request_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let inner = apply_tool(build_inner(prompt, files, model.model_number, &s.language, &request_id, thinking), tool);
    let outer = json!([null, inner.to_string()]).to_string();
    let mut query = vec![("at", s.at.clone()), ("hl", s.language.clone()), ("_reqid", (rand_u32() % 90_000 + 10_000).to_string()), ("rt", "c".to_string())];
    if !s.build_label.is_empty() {
        query.push(("bl", s.build_label.clone()));
    }
    if !s.session_id.is_empty() {
        query.push(("f.sid", s.session_id.clone()));
    }
    let mut req = http
        .post(acc.url("/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate"))
        .query(&query)
        .form(&[("at", s.at.as_str()), ("f.req", outer.as_str())])
        .header("Origin", "https://gemini.google.com")
        .header("Referer", "https://gemini.google.com/")
        .header("User-Agent", UA)
        .header("X-Same-Domain", "1")
        .header("Cookie", &s.cookie)
        .timeout(if tool.long_running() { Duration::from_secs(900) } else { Duration::from_secs(600) });
    for (k, mut v) in model_headers(model, &request_id, &s.generation_id, thinking)? {
        if k == MODEL_HEADER && *tool != Tool::Chat {
            v = tool_model_header(&v).map_err(|e| ProviderError::new(ErrorKind::BadRequest, e))?;
        }
        req = req.header(k, v);
    }
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| net_err("Gemini Web request failed", e))?,
        _ = crate::providers::stopped(cancel_rx) => return Err(ProviderError::cancelled()),
    };
    let status = resp.status().as_u16();
    adopt_cookies(acc, &s.cookie, &set_cookies(resp.headers())).await;
    if status != 200 {
        let body: String = resp.text().await.unwrap_or_default().chars().take(300).collect();
        return Err(ProviderError::from_status(status, None, &format!("Gemini Web: {body}")));
    }
    let mut stream = resp.bytes_stream();
    let mut data: Vec<u8> = Vec::new();
    let mut offset = 0usize;
    let mut saw_answer = false;
    loop {
        let wait = if tool.long_running() {
            TOOL_STREAM_TIMEOUT
        } else if saw_answer {
            STREAM_IDLE_TIMEOUT
        } else {
            FIRST_RESPONSE_TIMEOUT
        };
        let next = tokio::select! {
            n = tokio::time::timeout(wait, stream.next()) => n,
            _ = crate::providers::stopped(cancel_rx) => return Err(ProviderError::cancelled()),
        };
        let chunk = match next {
            Err(_) => return Err(ProviderError::new(ErrorKind::Timeout, format!("Gemini Web stopped sending for {}s", wait.as_secs()))),
            Ok(None) => break,
            Ok(Some(Err(e))) => return Err(net_err("Gemini Web stream broke", e)),
            Ok(Some(Ok(c))) => c,
        };
        data.extend_from_slice(&chunk);
        let mut finished = false;
        while let Some(nl) = data[offset..].iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&data[offset..offset + nl]).to_string();
            offset += nl + 1;
            let mut f = FrameInfo::default();
            inspect_line(&line, &mut f);
            if let Some(e) = f.error {
                return Err(ProviderError::new(ErrorKind::Server, e));
            }
            if let Some(l) = &f.label {
                live.label(l);
            }
            if let Some(t) = &f.text {
                saw_answer = true;
                let visible = if bridge { partial_bridge_content(t) } else { Some(split_thinking(&strip_citations(t)).1) };
                if let Some(v) = visible {
                    live.show(&v);
                }
            }
            finished |= f.finished;
        }
        if finished {
            break;
        }
    }
    let body = String::from_utf8_lossy(&data).to_string();
    parse_reply(&body).map_err(|e| e.to_provider(estimate_tokens(prompt)))
}

// ------------------------------------------------------------------ client

/// A file sent with a prompt.
#[derive(Debug, Clone, Default)]
pub struct InputFile {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}

/// What one generation asks for.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Model name; a `-canvas` / `-music` suffix picks that tool.
    pub model: String,
    /// "low" | "medium" | "high" (thinking level).
    pub effort: Option<String>,
    pub files: Vec<InputFile>,
    /// Overrides the tool the model suffix asks for.
    pub tool: Option<Tool>,
    /// Fetch generated images (into `Image::b64`).
    pub download_images: bool,
    /// The answer is tool-bridge JSON: stream only its `content` text.
    pub bridge: bool,
}

/// A finished generation.
#[derive(Debug, Clone, Default)]
pub struct Generated {
    pub reply: Reply,
    /// The public model name, with the tool suffix (`-canvas`).
    pub model: String,
}

/// A finished music request.
#[derive(Debug, Clone, Default)]
pub struct MusicResult {
    pub audio: Audio,
    pub data: Vec<u8>,
    pub conversation_id: String,
    pub model: String,
    pub text: String,
}

/// A finished video request.
#[derive(Debug, Clone, Default)]
pub struct VideoResult {
    pub video: Video,
    pub data: Vec<u8>,
    pub conversation_id: String,
    pub model: String,
    pub text: String,
}

/// Gemini Web for one configured account (cookie + slot + base URL).
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// No automatic redirects: downloads follow them by hand.
    media: reqwest::Client,
    acc: Arc<Account>,
}

fn media_client(proxy: Option<&str>) -> Result<reqwest::Client, ProviderError> {
    let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(30));
    if let Some(url) = proxy.filter(|p| !p.trim().is_empty()) {
        b = b.proxy(reqwest::Proxy::all(url).map_err(|e| ProviderError::new(ErrorKind::Other, format!("Invalid proxy URL: {e}")))?);
    }
    b.build().map_err(|e| ProviderError::new(ErrorKind::Other, format!("HTTP client error: {e}")))
}

fn media_err(e: ProviderError, what: &str) -> MediaError {
    if e.kind == ErrorKind::BadRequest {
        MediaError::new("invalid_request", e.message)
    } else {
        MediaError::new("upstream_error", format!("Gemini could not start {what} generation: {}", e.message))
    }
}

impl Client {
    pub fn new(http: &reqwest::Client, rt: &ResolvedModelRuntime) -> Result<Self, ProviderError> {
        Ok(Self { http: client_for(http, rt.proxy.as_deref())?, media: media_client(rt.proxy.as_deref())?, acc: Arc::new(Account::from_runtime(rt)?) })
    }

    pub fn auth_user(&self) -> &str {
        &self.acc.auth_user
    }

    /// The account's models (the session is set up when needed).
    pub async fn models(&self) -> Result<Vec<Model>, ProviderError> {
        Ok(session(&self.http, &self.acc, false).await?.models)
    }

    /// The base model and tool a requested name stands for.
    pub async fn resolve(&self, requested: &str) -> Result<(Model, Tool), ProviderError> {
        let models = self.models().await?;
        let (base, tool) = split_model(requested);
        let m = resolve_model(&base, &models).map_err(|e| ProviderError::new(ErrorKind::BadRequest, e))?;
        Ok((m.clone(), tool))
    }

    /// One prompt through Gemini Web, with retries (chat and canvas), one
    /// re-login on 401/403, and Gemini's canned error replies redone.
    /// Text streams through `tx` as it arrives.
    pub async fn generate(&self, prompt: &str, opts: &Options, tx: Option<mpsc::UnboundedSender<StreamChunk>>, cancel_rx: &mut watch::Receiver<bool>) -> Result<Generated, ProviderError> {
        let mut sess = session(&self.http, &self.acc, false).await?;
        let (base, suffix_tool) = split_model(&opts.model);
        let tool = opts.tool.clone().unwrap_or(suffix_tool);
        let model = resolve_model(&base, &sess.models).map_err(|e| ProviderError::new(ErrorKind::BadRequest, e))?.clone();
        let thinking = thinking_level(opts.effort.as_deref());
        let mut files = Vec::new();
        for f in opts.files.iter().take(MAX_UPLOADS) {
            let mime = if f.mime.is_empty() { "application/octet-stream" } else { f.mime.as_str() };
            let id = upload(&self.http, &sess, &f.name, mime, f.data.clone()).await?;
            files.push((id, f.name.clone()));
        }
        let max = if tool.retries() { MAX_ATTEMPTS } else { 1 };
        let mut live = Live::new(tx.clone());
        let mut reauthed = false;
        let mut attempt = 0;
        // Why the last try failed, shown with the retry note.
        let mut why = String::new();
        let reply = loop {
            attempt += 1;
            if attempt > 1 {
                let first: String = why.lines().next().unwrap_or("").chars().take(200).collect();
                live.send(StreamChunk::Notice(say!("Gemini Web: retrying ({attempt}/{max}) — {first}", "Gemini Web: đang thử lại ({attempt}/{max}) — {first}")));
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1 << (attempt - 2).min(4))) => {}
                    _ = crate::providers::stopped(cancel_rx) => return Err(ProviderError::cancelled()),
                }
            }
            live.reset();
            match generate_once(&self.http, &self.acc, &sess, &model, prompt, &files, thinking, &tool, opts.bridge, &mut live, cancel_rx).await {
                Ok(r) if is_error_reply(&r.text) && attempt < max => {
                    why = format!("Gemini answered \"{}\"", r.text.trim());
                    continue;
                }
                Ok(r) => break r,
                Err(e) if e.kind == ErrorKind::Cancelled => return Err(e),
                Err(e) if matches!(e.status, Some(401 | 403)) && !reauthed => {
                    // Expired session: set it up again (rotating the cookies) once.
                    reauthed = true;
                    sess = session(&self.http, &self.acc, true).await?;
                    attempt -= 1;
                }
                Err(e) if e.retryable() && attempt < max => {
                    why = e.message.clone();
                    continue;
                }
                Err(e) => return Err(e),
            }
        };
        if is_error_reply(&reply.text) {
            return Err(ProviderError::new(ErrorKind::Server, format!("Gemini Web answered with an error: {}", reply.text.trim())));
        }
        let mut reply = reply;
        if opts.download_images {
            for img in reply.images.iter_mut().filter(|i| i.generated) {
                match self.download_image(&img.url).await {
                    Ok((data, mime)) => {
                        img.b64 = base64::engine::general_purpose::STANDARD.encode(data);
                        if !mime.is_empty() {
                            img.mime = mime;
                        }
                    }
                    Err(e) => eprintln!("Gemini Web: generated image download failed: {e}"),
                }
            }
        }
        let name = match tool {
            Tool::Canvas => format!("{}-canvas", model.id),
            Tool::Music(_) => format!("{}-music", model.id),
            _ => model.id.clone(),
        };
        Ok(Generated { reply, model: name })
    }

    /// A generated image (2048 px), with the cookies.
    pub async fn download_image(&self, url: &str) -> Result<(Vec<u8>, String), String> {
        let cookie = session(&self.http, &self.acc, false).await.map_err(|e| e.message)?.cookie;
        fetch_media(&self.media, sized_image_url(url)?, &cookie, MAX_IMAGE_BYTES, |ct| ct.starts_with("image/"), Duration::from_secs(120)).await
    }

    /// Generated audio or video, with the cookies and the account slot.
    async fn download_media(&self, url: &str, video: bool) -> Result<(Vec<u8>, String), String> {
        let cookie = session(&self.http, &self.acc, false).await.map_err(|e| e.message)?.cookie;
        let mut u = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        if !self.acc.auth_user.is_empty() {
            let kept: Vec<(String, String)> = u.query_pairs().filter(|(k, _)| k != "authuser").map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
            u.query_pairs_mut().clear().extend_pairs(kept).append_pair("authuser", &self.acc.auth_user);
        }
        let not_text = |ct: &str| !ct.starts_with("text/") && !ct.contains("json");
        let limit = if video { MAX_VIDEO_BYTES } else { MAX_AUDIO_BYTES };
        fetch_media(&self.media, u, &cookie, limit, not_text, Duration::from_secs(300)).await
    }

    /// The newest turn of a conversation (`hNvQHb`): its text and candidates.
    pub async fn read_conversation(&self, cid: &str) -> Result<(String, Vec<Value>), ProviderError> {
        let s = session(&self.http, &self.acc, false).await?;
        let inner = json!([cid, 10, null, 1, [1], [4], null, 1]).to_string();
        let freq = json!([[["hNvQHb", inner, null, "generic"]]]).to_string();
        let mut query = vec![
            ("rpcids", "hNvQHb".to_string()),
            ("hl", if s.language.is_empty() { "en".into() } else { s.language.clone() }),
            ("_reqid", (rand_u32() % 90_000 + 10_000).to_string()),
            ("rt", "c".into()),
            ("source-path", format!("{}/{}", self.acc.source_path(), cid.trim_start_matches("c_"))),
        ];
        if !s.build_label.is_empty() {
            query.push(("bl", s.build_label.clone()));
        }
        if !s.session_id.is_empty() {
            query.push(("f.sid", s.session_id.clone()));
        }
        let mut header = vec![Value::Null; 17];
        header[0] = json!(1);
        header[8] = json!([4, 5, 6, 8, 16]);
        header[16] = json!(s.generation_id);
        let resp = self
            .http
            .post(self.acc.url("/_/BardChatUi/data/batchexecute"))
            .query(&query)
            .form(&[("at", s.at.as_str()), ("f.req", freq.as_str())])
            .header("Origin", "https://gemini.google.com")
            .header("Referer", "https://gemini.google.com/")
            .header("User-Agent", UA)
            .header("X-Same-Domain", "1")
            .header("Cookie", &s.cookie)
            .header(MODEL_HEADER, Value::Array(header).to_string())
            .header("x-goog-ext-73010989-jspb", "[0]")
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| net_err("read conversation request failed", e))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(ProviderError::from_status(status, None, &format!("read conversation failed with HTTP status {status}")));
        }
        let body = resp.bytes().await.map_err(|e| net_err("read conversation", e))?;
        if body.len() > 32 << 20 {
            return Err(ProviderError::new(ErrorKind::Server, "conversation response is too large"));
        }
        Ok(parse_conversation(&String::from_utf8_lossy(&body)))
    }

    /// Poll the conversation until `found` returns media, `classify` an
    /// error, or the deadline passes.
    async fn poll<T>(&self, cid: &str, deadline: Instant, text: &mut String, clean: fn(&str) -> String, found: fn(&[Value]) -> Option<T>, classify: fn(&str) -> Option<MediaError>, what: &str) -> Result<T, MediaError> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(MediaError::new("timeout", format!("{what} was not ready before the deadline; it may still appear in Gemini Web conversation {cid}")));
            }
            tokio::time::sleep(MEDIA_POLL.min(left)).await;
            if Instant::now() >= deadline {
                continue;
            }
            match self.read_conversation(cid).await {
                Ok((t, cands)) => {
                    if !t.trim().is_empty() {
                        *text = clean(&t);
                    }
                    if let Some(v) = found(&cands) {
                        return Ok(v);
                    }
                    if let Some(e) = classify(text) {
                        return Err(e);
                    }
                }
                Err(e) => eprintln!("Gemini Web: polling {cid} failed: {}", e.message),
            }
        }
    }

    /// Make a song: start it, poll the conversation, download the audio.
    pub async fn generate_music(&self, prompt: &str, model: &str, mut cfg: MusicConfig, timeout: Duration) -> Result<MusicResult, MediaError> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err(MediaError::new("invalid_request", "prompt is required"));
        }
        cfg.validate().map_err(|e| MediaError::new("invalid_request", e))?;
        let deadline = Instant::now() + timeout;
        let (base, _) = split_model(model);
        let opts = Options { model: base, tool: Some(Tool::Music(cfg)), ..Default::default() };
        let (_keep, mut cancel) = watch::channel(false);
        let g = match tokio::time::timeout(timeout, self.generate(prompt, &opts, None, &mut cancel)).await {
            Err(_) => return Err(MediaError::new("timeout", "Gemini did not answer the music request in time")),
            Ok(r) => r.map_err(|e| media_err(e, "music"))?,
        };
        let cid = g.reply.conversation_id.clone();
        let mut text = g.reply.text.trim().to_string();
        let audio = match g.reply.audios.first() {
            Some(a) => a.clone(),
            None => {
                if let Some(e) = classify_music_reply(&text) {
                    return Err(e);
                }
                if cid.is_empty() {
                    return Err(MediaError::new("no_video", "Gemini returned no music").with_provider(&text));
                }
                let found = |c: &[Value]| c.iter().flat_map(extract_audio).next();
                self.poll(&cid, deadline, &mut text, |t| t.trim().to_string(), found, classify_music_reply, "Music").await?
            }
        };
        let (data, ct) = self
            .download_media(&audio.url, false)
            .await
            .map_err(|e| MediaError::new("download_failed", format!("Generated music could not be downloaded: {e}; it is still available in Gemini Web conversation {cid}")))?;
        let mut audio = audio;
        if audio.mime.is_empty() {
            audio.mime = ct;
        }
        Ok(MusicResult { audio, data, conversation_id: cid, model: g.model, text })
    }

    /// Make a video: start it, poll the conversation, download the MP4.
    pub async fn generate_video(&self, prompt: &str, model: &str, aspect: Aspect, timeout: Duration) -> Result<VideoResult, MediaError> {
        let deadline = Instant::now() + timeout;
        let opts = Options { model: model.to_string(), tool: Some(Tool::Video(aspect)), ..Default::default() };
        let (_keep, mut cancel) = watch::channel(false);
        let g = match tokio::time::timeout(timeout, self.generate(prompt, &opts, None, &mut cancel)).await {
            Err(_) => return Err(MediaError::new("timeout", "Gemini did not answer the video request in time")),
            Ok(r) => r.map_err(|e| media_err(e, "video"))?,
        };
        let cid = g.reply.conversation_id.clone();
        let mut text = strip_video_placeholders(&g.reply.text);
        let video = match g.reply.videos.first() {
            Some(v) => v.clone(),
            None => {
                if let Some(e) = classify_video_reply(&text) {
                    return Err(e);
                }
                if cid.is_empty() {
                    return Err(MediaError::new("no_video", "Gemini returned neither a video nor a conversation to poll").with_provider(&text));
                }
                let found = |c: &[Value]| c.iter().flat_map(extract_videos).next();
                self.poll(&cid, deadline, &mut text, strip_video_placeholders, found, classify_video_reply, "Video").await?
            }
        };
        let fail = |e: String| MediaError::new("download_failed", format!("Generated video could not be downloaded: {e}; it is still available in Gemini Web conversation {cid}"));
        let (data, ct) = self.download_media(&video.url, true).await.map_err(fail)?;
        if !is_mp4(&data) {
            return Err(fail(format!("downloaded data is not an MP4 video ({ct})")));
        }
        let mut video = video;
        if video.duration == 0.0 {
            video.duration = mp4_duration(&data);
        }
        if video.mime.is_empty() {
            video.mime = if ct.is_empty() { "video/mp4".into() } else { ct };
        }
        Ok(VideoResult { video, data, conversation_id: cid, model: g.model, text })
    }
}

// ------------------------------------------------------------------ cookies pushed from outside

/// Where the live cookies came from and when (for the admin API).
#[derive(Debug, Clone, Default)]
pub struct CookieInfo {
    pub source: String,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

static COOKIE_INFO: LazyLock<std::sync::Mutex<CookieInfo>> = LazyLock::new(Default::default);

/// Why a cookie push failed: `bad` = the cookies themselves.
#[derive(Debug, Clone)]
pub struct CookiePushError {
    pub bad: bool,
    pub message: String,
}

fn clean_cookie(v: &str) -> String {
    v.trim().trim_matches('"').trim_matches('\'').trim_end_matches(';').to_string()
}

/// Check `header` with Google and make it the live session of the account
/// `rt` describes with that cookie. `Ok(false)`: unchanged (same PSIDTS).
/// The caller saves the header as the provider's key.
pub async fn push_cookies(http: &reqwest::Client, rt: &ResolvedModelRuntime, header: &str) -> Result<bool, CookiePushError> {
    let header = header.trim();
    let bad = |m: &str| CookiePushError { bad: true, message: m.into() };
    let psid = cookie_value(header, "__Secure-1PSID").map(|v| clean_cookie(&v)).filter(|v| !v.is_empty()).ok_or_else(|| bad("cookies must include __Secure-1PSID"))?;
    let psidts = cookie_value(header, "__Secure-1PSIDTS").map(|v| clean_cookie(&v)).filter(|v| !v.is_empty()).ok_or_else(|| bad("cookies must include __Secure-1PSIDTS"))?;
    let _ = psid;
    let old = Account::from_runtime(rt).ok();
    if let Some(old) = &old {
        let sessions = SESSIONS.lock().await;
        if sessions.get(&old.key).is_some_and(|s| cookie_value(&s.cookie, "__Secure-1PSIDTS").map(|v| clean_cookie(&v)).as_deref() == Some(psidts.as_str())) {
            return Ok(false);
        }
    }
    let mut next_rt = rt.clone();
    next_rt.api_key = header.to_string();
    let acc = Account::from_runtime(&next_rt).map_err(|e| bad(&e.message))?;
    let http = client_for(http, rt.proxy.as_deref()).map_err(|e| CookiePushError { bad: false, message: e.message })?;
    match open_session(&http, &acc, &acc.configured).await {
        Ok(s) => {
            save_live(&acc.key, &s.cookie);
            SESSIONS.lock().await.insert(acc.key.clone(), s);
            *COOKIE_INFO.lock().unwrap() = CookieInfo { source: "admin-api".into(), updated_at: Some(chrono::Utc::now()) };
            Ok(true)
        }
        Err(e) if e.kind == ErrorKind::Auth || e.kind == ErrorKind::BadRequest => Err(bad("cookies rejected by Google")),
        Err(_) => Err(CookiePushError { bad: false, message: "could not verify cookies with Google; the current session was left unchanged".into() }),
    }
}

/// The live session's PSID fingerprint, age and source (`None`: no session).
pub async fn cookie_status(rt: &ResolvedModelRuntime) -> Option<(String, u64, CookieInfo)> {
    let acc = Account::from_runtime(rt).ok()?;
    let sessions = SESSIONS.lock().await;
    let s = sessions.get(&acc.key);
    let cookie = s.map(|s| s.cookie.clone()).unwrap_or_else(|| acc.configured.clone());
    let psid = cookie_value(&cookie, "__Secure-1PSID").filter(|v| !v.is_empty())?;
    let mut info = COOKIE_INFO.lock().unwrap().clone();
    if info.source.is_empty() {
        info.source = if s.is_some_and(|s| s.cookie != acc.configured) { "rotation".into() } else { "config".into() };
    }
    let age = s.map(|s| s.made.elapsed().as_secs()).unwrap_or(0);
    Some((fingerprint(&psid)[..12].to_string(), age, info))
}

// ------------------------------------------------------------------ the agent's model call

fn media_dir() -> std::path::PathBuf {
    crate::config::data_dir().join("media").join("gemini_web")
}

fn save_media(name: &str, data: &[u8]) -> Option<std::path::PathBuf> {
    let dir = media_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let path = dir.join(format!("{stamp}-{}", if safe.is_empty() { "file".into() } else { safe }));
    std::fs::write(&path, data).ok()?;
    Some(path)
}

/// Markdown links for what the answer made, saved under `<data>/media/gemini_web/`.
fn media_links(reply: &Reply) -> String {
    let mut out = Vec::new();
    for (i, img) in reply.images.iter().filter(|i| i.generated).enumerate() {
        let saved = base64::engine::general_purpose::STANDARD.decode(&img.b64).ok().filter(|d| !d.is_empty()).and_then(|d| {
            let ext = img.mime.rsplit('/').next().unwrap_or("png").replace("jpeg", "jpg");
            save_media(&format!("image-{}.{ext}", i + 1), &d)
        });
        match saved {
            Some(p) => out.push(format!("![{}]({})", if img.title.is_empty() { "image" } else { &img.title }, p.display().to_string().replace('\\', "/"))),
            None => out.push(format!("![image]({})", img.url)),
        }
    }
    out.join("\n")
}

/// One model call through Gemini Web.
pub async fn stream(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    let client = Client::new(http, runtime)?;
    let conversation = conversation_prompt(system_prompt, messages);
    let usage_of = |prompt: &str, r: &Reply| LlmUsage {
        prompt_tokens: if r.prompt_tokens > 0 { r.prompt_tokens } else { estimate_tokens(prompt) },
        completion_tokens: if r.completion_tokens > 0 { r.completion_tokens } else { estimate_tokens(&r.text) + estimate_tokens(&r.reasoning) },
        ..Default::default()
    };

    // A "-music" model makes a song and links the saved file.
    if is_music_model(&runtime.model) {
        let latest = latest_words(messages);
        let _ = chunk_tx.send(StreamChunk::Notice(say!("Gemini Web: making music (this can take a few minutes)", "Gemini Web: đang làm nhạc (có thể mất vài phút)")));
        let r = tokio::select! {
            r = client.generate_music(&latest, &runtime.model, MusicConfig::default(), Duration::from_secs(300)) => r,
            _ = crate::providers::stopped(cancel_rx) => return Err(ProviderError::cancelled()),
        };
        let r = r.map_err(|e| ProviderError::new(ErrorKind::Server, e.to_string()))?;
        let name = if r.audio.file_name.is_empty() { "music.mp3".to_string() } else { r.audio.file_name.clone() };
        let link = save_media(&name, &r.data).map(|p| format!("[{name}]({})", p.display().to_string().replace('\\', "/"))).unwrap_or_default();
        let content = [r.text.trim(), link.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join("\n\n");
        let _ = chunk_tx.send(StreamChunk::TextDelta(content.clone()));
        return Ok(LlmResponse { content, finish_reason: "stop".into(), ..Default::default() });
    }

    let mut opts = Options {
        model: runtime.model.clone(),
        effort: runtime.reasoning_effort.clone(),
        files: Vec::new(),
        tool: None,
        download_images: true,
        bridge: !tools.is_empty(),
    };
    if runtime.supports_images != Some(false) {
        for (i, (mime, data)) in latest_images(messages).into_iter().enumerate() {
            let ext = mime.rsplit('/').next().unwrap_or("png").to_string();
            opts.files.push(InputFile { name: format!("image_{}.{ext}", i + 1), mime, data });
        }
    }
    let base_prompt = if opts.bridge { bridge_prompt(tools, &conversation) } else { conversation };
    let mut prompt = base_prompt.clone();
    let mut bridge_tries = 0;
    loop {
        let g = client.generate(&prompt, &opts, Some(chunk_tx.clone()), cancel_rx).await?;
        let reply = g.reply;
        let usage = usage_of(&prompt, &reply);
        if !opts.bridge {
            let mut content = clean_generated_text(&reply.text);
            let links = media_links(&reply);
            if !links.is_empty() {
                content = if content.is_empty() { links } else { format!("{content}\n\n{links}") };
            }
            let _ = chunk_tx.send(StreamChunk::Reset);
            let _ = chunk_tx.send(StreamChunk::TextDelta(content.clone()));
            return Ok(LlmResponse { content, reasoning: reply.reasoning, usage, finish_reason: "stop".into(), ..Default::default() });
        }
        match parse_bridge(&reply.text, tools) {
            Ok((calls, content)) => {
                let _ = chunk_tx.send(StreamChunk::Reset);
                if calls.is_empty() {
                    let _ = chunk_tx.send(StreamChunk::TextDelta(content.clone()));
                }
                let finish = if calls.is_empty() { "stop" } else { "tool_calls" };
                return Ok(LlmResponse { content, reasoning: reply.reasoning, tool_calls: calls, usage, finish_reason: finish.into(), ..Default::default() });
            }
            Err(why) if bridge_tries + 1 < MAX_BRIDGE_ATTEMPTS => {
                bridge_tries += 1;
                // Words beside such a call are on the screen already.
                let _ = chunk_tx.send(StreamChunk::Reset);
                let _ = chunk_tx.send(StreamChunk::Notice(say!("Gemini Web: unusable tool call ({why}); asking again", "Gemini Web: lệnh gọi công cụ không dùng được ({why}); đang hỏi lại")));
                prompt = format!("{base_prompt}\n\n{}", repair_note(&why));
            }
            Err(why) => return Err(ProviderError::new(ErrorKind::Server, format!("Gemini Web wrote no usable tool call: {why}"))),
        }
    }
}

/// The note added to a prompt after an unusable tool call.
pub fn repair_note(why: &str) -> String {
    format!("Your previous reply could not be used: {why}. Reply again with one JSON object inside a single ```json code fence, exactly matching the output schema above, and set every required argument.")
}

/// gemini-web-to-api's estimate: one token per CJK character, four other
/// characters per token.
pub fn estimate_tokens(text: &str) -> i64 {
    let (mut cjk, mut other) = (0i64, 0i64);
    for c in text.chars() {
        let u = c as u32;
        let is_cjk = u >= 0x1100
            && matches!(u,
                0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF | 0xD7B0..=0xD7FF // Hangul
                | 0x3041..=0x309F // Hiragana
                | 0x30A1..=0x30FA | 0x30FD..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF6F | 0xFF71..=0xFF9D // Katakana
                | 0x2E80..=0x2FDF | 0x3005 | 0x3007 | 0x3021..=0x3029 | 0x3038..=0x303B | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF // Han
            );
        if is_cjk {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + (other + 3) / 4
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_frame(entries: Value, tiers: Value) -> String {
        let mut status = vec![Value::Null; 18];
        status[14] = json!(1000);
        status[15] = entries;
        status[16] = tiers;
        let record = json!([["wrb.fr", "otAQ7b", Value::Array(status).to_string(), null, null, null, "generic"]]).to_string();
        format!(")]}}'\n\n42\n[[\"wrb.fr\",\"other\",\"[]\"]]\n{}\n{record}\n12\n[[\"di\",0]]\n", record.len())
    }

    fn entry(id: &str, category: &str, display: &str, number: i64) -> Value {
        let mut e = vec![Value::Null; 20];
        e[0] = json!(id);
        e[1] = json!(category);
        e[11] = json!(display);
        e[17] = json!(number);
        Value::Array(e)
    }

    #[test]
    fn models_come_from_the_user_status_rpc() {
        let body = status_frame(json!([entry("flash-id", "Fast", "Gemini 3.8 Flash", 1), entry("pro-id", "Pro", "Gemini 3.1 Pro", 3)]), json!([8]));
        let models = parse_models(&body).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-3.8-flash");
        assert_eq!((models[1].capacity, models[1].capacity_field, models[1].model_number), (2, 12, 3));
        for (ask, want) in [("", "flash-id"), ("gemini-fast", "flash-id"), ("gemini-pro", "pro-id"), ("gemini-advanced", "pro-id"), ("Gemini 3.1 Pro", "pro-id"), ("pro-id", "pro-id")] {
            assert_eq!(resolve_model(ask, &models).unwrap().model_id, want, "{ask}");
        }
        assert!(resolve_model("gpt-4", &models).unwrap_err().contains("gemini-3.8-flash"));
        assert!(parse_models(r#")]}'
[["wrb.fr","otAQ7b",null,null,null,[7]]]"#).unwrap_err().contains("refused"));
    }

    #[test]
    fn model_header_layout() {
        let m = Model { id: "p".into(), display: String::new(), model_id: "abc".into(), capacity: 2, capacity_field: 12, model_number: 3, aliases: vec![] };
        let h = model_headers(&m, "REQ", "GEN", 4).unwrap();
        let v: Value = serde_json::from_str(&h[0].1).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 17);
        assert_eq!((v[0].clone(), v[4].clone(), v[11].clone(), v[14].clone(), v[15].clone(), v[16].clone()), (json!(1), json!("abc"), json!(2), json!(3), json!(4), json!("GEN")));
        assert_eq!(h[1].1, r#"["REQ",1]"#);
        let inner = build_inner("hi", &[("fid".into(), "a.png".into())], 3, "vi", "REQ", 2);
        assert_eq!(inner.as_array().unwrap().len(), 81);
        assert_eq!(inner[0], json!(["hi", 0, null, [[["fid"], "a.png"]], null, null, 0]));
        assert_eq!((inner[79].clone(), inner[80].clone(), inner[59].clone()), (json!(3), json!(2), json!("REQ")));
    }

    fn answer_frame(text: &str) -> String {
        let payload = json!([null, "c_1", null, null, [["rc_1", [text]]]]).to_string();
        json!([["wrb.fr", null, payload]]).to_string()
    }

    #[test]
    fn replies_labels_errors_and_rejections() {
        let label = json!([["wrb.fr", null, json!([null, null, {"7": ["", null, null, null, null, ["Planning the answer"]], "44": true}]).to_string()]]).to_string();
        let body = format!(")]}}'\n\n10\n{label}\n20\n{}\n9\n{}\n[[\"e\",4]]\n", answer_frame("Hel"), answer_frame("Hello [cite: 1]."));
        let r = parse_reply(&body).unwrap();
        assert_eq!(r.text, "Hello.");
        assert_eq!(r.reasoning, "Planning the answer");
        let bard = r#"[["wrb.fr",null,null,null,null,[13,null,[["type.googleapis.com/assistant.boq.bard.application.BardErrorInfo",[1152]]]]]]"#;
        assert!(matches!(parse_reply(bard), Err(ReplyError::Bard(m)) if m.contains("1152")));
        // An answer about such an error is one, also in front of a real one.
        let about = "BardErrorInfo 1037 means that you asked too often.";
        assert_eq!(parse_reply(&answer_frame(about)).unwrap().text, about);
        assert!(matches!(parse_reply(&format!("{}\n{bard}", answer_frame(about))), Err(ReplyError::Bard(m)) if m.contains("1152") && !m.contains("1037")));
        assert_eq!(parse_reply(r#"[["wrb.fr",null,null,null,null,[3]]]"#), Err(ReplyError::Rejected(3)));
        assert_eq!(split_thinking("<ctrl94>thought plan<ctrl95>answer"), ("plan".into(), "answer".into()));
        assert_eq!(strip_auto_links("see [https://a.b/c](https://a.b/c) and [docs](https://a.b)"), "see https://a.b/c and [docs](https://a.b)");
        assert!(is_error_reply("  Something went wrong. "));
    }

    #[test]
    fn generated_and_linked_images() {
        let mut meta = vec![Value::Null; 6];
        meta[2] = json!("cat.png");
        meta[3] = json!("https://lh3.googleusercontent.com/gg/abc");
        meta[4] = json!("image/png");
        meta[5] = json!([1024, 768]);
        let mut cand = vec![Value::Null; 13];
        cand[1] = json!(["Here is a cat: https://example.com/photo.jpg"]);
        let mut media = vec![Value::Null; 8];
        media[7] = json!([[[[null, null, null, Value::Array(meta)]]]]);
        cand[12] = Value::Array(media);
        let payload = json!([null, "c_9", null, null, [Value::Array(cand)]]).to_string();
        let body = json!([["wrb.fr", null, payload]]).to_string();
        let r = parse_reply(&body).unwrap();
        assert_eq!(r.conversation_id, "c_9");
        assert_eq!(r.images.len(), 2);
        assert!(r.images[0].generated && r.images[0].title == "cat.png" && r.images[0].width == 1024);
        assert_eq!(r.images[1].url, "https://example.com/photo.jpg");
        assert!(normalize_image_url("https://fonts.gstatic.com/x.png").is_none());
        assert!(normalize_image_url("https://example.com/page").is_none());
        assert!(trusted_media_host("lh3.googleusercontent.com") && !trusted_media_host("evil.com"));
    }

    #[test]
    fn cookie_files_in_every_shape() {
        let want = "__Secure-1PSID=p; __Secure-1PSIDTS=t";
        assert_eq!(cookie_header_from_file("\u{feff}__Secure-1PSID=p; __Secure-1PSIDTS=t\n").unwrap(), want);
        assert_eq!(cookie_header_from_file("GET /x HTTP/2\nHost: gemini.google.com\nCookie: __Secure-1PSID=p; __Secure-1PSIDTS=t\n").unwrap(), want);
        let netscape = "# Netscape HTTP Cookie File\n.google.com\tTRUE\t/\tTRUE\t0\t__Secure-1PSID\tp\n#HttpOnly_.google.com\tTRUE\t/\tTRUE\t0\t__Secure-1PSIDTS\tt\n.youtube.com\tTRUE\t/\tTRUE\t0\tYSC\ty\n";
        assert_eq!(cookie_header_from_file(netscape).unwrap(), want);
        let json = r#"[{"name":"__Secure-1PSID","value":"p","domain":".google.com"},{"name":"__Secure-1PSIDTS","value":"t","domain":".google.com"},{"name":"X","value":"1","domain":"example.com"}]"#;
        assert_eq!(cookie_header_from_file(json).unwrap(), want);
        assert_eq!(cookie_header_from_file(r#"{"cookies":"__Secure-1PSID=p; __Secure-1PSIDTS=t"}"#).unwrap(), want);
        assert_eq!(cookie_header_from_file("rawpsid").unwrap(), "__Secure-1PSID=rawpsid");
        assert!(cookie_header_from_file("SID=x; HSID=y").is_err());
        assert!(cookie_header_from_file("  ").is_err());
    }

    #[test]
    fn cookies_merge_apply_and_normalize() {
        assert_eq!(normalize_cookie_input("abc123"), "__Secure-1PSID=abc123");
        assert_eq!(normalize_cookie_input("Cookie: a=1; b=2"), "a=1; b=2");
        assert_eq!(merge_cookie_headers(&["a=1; b=2", "b=3; c=4"]), "a=1; b=3; c=4");
        let set = vec![
            parse_set_cookie("__Secure-1PSIDTS=new; Path=/; Secure").unwrap(),
            parse_set_cookie("old=x; Max-Age=0").unwrap(),
            parse_set_cookie("NID=n; expires=Fri, 01-Jan-2027 00:00:00 GMT").unwrap(),
        ];
        let (h, changed) = apply_set_cookies("__Secure-1PSID=p; __Secure-1PSIDTS=ts; old=y", &set);
        assert!(changed);
        assert_eq!(h, "__Secure-1PSID=p; __Secure-1PSIDTS=new; NID=n");
        assert_eq!(cookie_value(&h, "NID").as_deref(), Some("n"));
    }

    #[test]
    fn a_variable_that_is_not_set_is_no_cookie() {
        let account = |cookie: &str, base: &str| {
            let mut c = crate::config::Config::default();
            c.providers.insert("gemini_web".into(), crate::config::ProviderConfig { api_key: Some(cookie.into()), api_base: Some(base.into()), ..Default::default() });
            Account::from_runtime(&crate::config::gemini_web_runtime(&c))
        };
        for (cookie, base) in [
            ("${PUNI_NO_COOKIE}", ""),
            ("Cookie: ${PUNI_NO_COOKIE}", ""),
            ("__Secure-1PSID=g.a000; __Secure-1PSIDTS=${PUNI_NO_COOKIE}", ""),
            ("g.a000", "https://${PUNI_NO_COOKIE}/"),
        ] {
            let e = account(cookie, base).err().expect(cookie);
            assert!(e.kind == ErrorKind::NoApiKey && e.message.contains("PUNI_NO_COOKIE") && e.message.contains("Gemini Web"), "{cookie}: {}", e.message);
        }
        for (cookie, sent) in [("g.a000", "__Secure-1PSID=g.a000"), ("a=x${ab}9; __Secure-1PSID=g.a000", "a=x${ab}9; __Secure-1PSID=g.a000")] {
            assert_eq!(account(cookie, "").ok().map(|a| a.configured).as_deref(), Some(sent));
        }
        assert!(account("", "").err().is_some_and(|e| e.message.contains("cookies")), "none at all: as ever");
    }

    fn tools() -> Vec<Value> {
        vec![json!({"type": "function", "function": {"name": "read_file", "description": "Read a file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}})]
    }

    #[test]
    fn bridge_parses_calls_content_and_repairs() {
        let (calls, content) = parse_bridge("```json\n{\"tool_calls\":[{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}]}\n```", &tools()).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert!(content.is_empty());
        // Raw newlines inside strings, arguments as a string, nested function shape.
        let (calls, _) = parse_bridge("{\"tool_calls\":[{\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b\\\"}\"}}]}", &tools()).unwrap();
        assert_eq!(calls[0].arguments, r#"{"path":"b"}"#);
        let (_, content) = parse_bridge("```json\n{\"content\":\"line one\nline two\"}\n```", &tools()).unwrap();
        assert_eq!(content, "line one\nline two");
        assert!(parse_bridge(r#"{"tool_calls":[{"name":"read_file","arguments":{}}]}"#, &tools()).unwrap_err().contains("path"));
        assert!(parse_bridge(r#"{"tool_calls":[{"name":"nope","arguments":{}}]}"#, &tools()).is_err());
        assert_eq!(parse_bridge("Just text.", &tools()).unwrap().1, "Just text.");
    }

    /// Tools whose arguments have a `content` of their own.
    fn writers() -> Vec<Value> {
        let tool = |name: &str, description: &str, properties: Value, required: Value| json!({ "type": "function", "function": { "name": name, "description": description, "parameters": { "type": "object", "properties": properties, "required": required } } });
        vec![
            tool("write_file", "Write a file", json!({ "path": { "type": "string" }, "content": { "type": "string" } }), json!(["path", "content"])),
            tool("todo_write", "Keep the task list", json!({ "todos": { "type": "array" } }), json!(["todos"])),
        ]
    }

    /// (The file's text used to be shown as the answer, and no file was written.)
    #[test]
    fn a_slip_in_a_call_is_mended() {
        let call = r#"{"name":"write_file","arguments":{"path":"a.txt","content":"hello"}}"#;
        let whole = format!(r#"{{"tool_calls":[{call}]}}"#);
        let nested = json!({ "type": "function", "function": { "name": "write_file", "arguments": r#"{"path":"a.txt","content":"hello"}"# } }).to_string();
        let slips = [
            whole.clone(),
            whole[..whole.len() - 1].to_string(),
            whole[..whole.len() - 2].to_string(),
            whole[..whole.len() - 3].to_string(),
            whole.replace("}}]}", "}]}"),
            whole.replace("}}]}", "}}}"),
            format!("```json\n{}\n```", &whole[..whole.len() - 1]),
            format!("Mình ghi tệp đây:\n```json\n{}\n```", &whole[..whole.len() - 1]),
            whole[1..].to_string(),
            format!("{{{whole}}}"),
            call.to_string(),
            call[..call.len() - 1].to_string(),
            format!("[{call}]"),
            format!("Mình ghi tệp đây:\n```json\n{call}\n```"),
            format!("{call}\n{{\"content\":\"Đã ghi xong.\"}}"),
            format!(r#"{{"tool_call":{call}}}"#),
            format!(r#"{{"tool_calls":{call}}}"#),
            format!(r#"{{"response":{whole}}}"#),
            nested,
        ];
        for slip in slips {
            let (calls, content) = parse_bridge(&slip, &writers()).unwrap_or_else(|e| panic!("{slip}: {e}"));
            assert!(calls.len() == 1 && calls[0].name == "write_file" && content.is_empty(), "{slip}: {content}");
            assert_eq!(serde_json::from_str::<Value>(&calls[0].arguments).unwrap(), json!({ "path": "a.txt", "content": "hello" }), "{slip}");
        }
        let two = format!("{call}\n{}", call.replace("a.txt", "b.txt"));
        assert_eq!(parse_bridge(&two, &writers()).unwrap().0.len(), 2);
    }

    #[test]
    fn an_unclear_call_is_asked_for_again() {
        for reply in [
            // Broken off: neither half a file nor half a list.
            r#"{"tool_calls":[{"name":"write_file","arguments":{"path":"a.txt","content":"hel"#,
            r#"{"tool_calls":[{"name":"write_file","arguments":{"path":"a.txt","content":"hello""#,
            r#"{"tool_calls":[{"name":"todo_write","arguments":{"todos":[{"content":"one","status":"pending"}"#,
            r#"{"name":"todo_write","arguments":{"todos":[{"content":"one","status":"pending"}"#,
            // Quotes that end the text too early, a comma too many, no JSON.
            r#"{"tool_calls":[{"name":"write_file","arguments":{"path":"a.txt","content":"say "hi" now"}}]}"#,
            r#"{"tool_calls":[{"name":"write_file","arguments":{"path":"a.txt","content":"hello"}},]}"#,
            r#"{name: "write_file", arguments: {"path":"a.txt","content":"hello"}}"#,
            // Which of it is meant?
            r#"{"name":"write_file","path":"a.txt","content":"hello"}"#,
            r#"{"path":"a.txt","content":"hello"}"#,
            r#"{"action":{"name":"write_file","arguments":{"path":"a.txt","content":"hello"}}}"#,
            r#"{"name":"write_file","arguments":{"path":"a.txt","content":"hello"},"content":"Đã ghi xong."}"#,
            r#"{"name":"write_file","arguments":{"path":"a.txt","content":"hello"}} would write it."#,
            r#"{"tool_calls":[]}"#,
        ] {
            let e = parse_bridge(reply, &writers()).map(|(c, t)| (c.len(), t)).expect_err(reply);
            assert!(e.contains("not valid JSON"), "{reply}: {e}");
        }
    }

    #[test]
    fn json_the_user_asked_for_stays_the_answer() {
        let functions = Value::Array(writers().iter().map(|t| t["function"].clone()).collect()).to_string();
        for reply in [
            r#"{"article":{"title":"T","content":"text"}}"#,
            r#"[{"title":"a","content":"x"},{"title":"b","content":"y"}]"#,
            "```json\n{\"posts\":[{\"content\":\"x\"}]}\n```",
            r#"{"name":"Nam","arguments":{"content":"x"}}"#,
            r#"{"a":{"content":"x"}"#,
            r#"Gửi thế này: {"model":"m","messages":[{"role":"user","content":"hi"}]} là được."#,
            r#"Viết thế này: fn f() { return {"content": "x"}; }"#,
            functions.as_str(),
        ] {
            let (calls, content) = parse_bridge(reply, &writers()).unwrap_or_else(|e| panic!("{reply}: {e}"));
            assert!(calls.is_empty() && content == reply, "{reply}: {content}");
        }
        // The answer of the bridge, also with a slip or words around it.
        for reply in [r#"{"content":"hello"}"#, r#"{"content":"hello""#, r#"{{"content":"hello"}}"#, r#"A { opens it. {"content":"hello"}"#, r#"{"tool_calls":null,"content":"hello"}"#] {
            assert_eq!(parse_bridge(reply, &writers()).unwrap().1, "hello", "{reply}");
        }
    }

    #[test]
    fn pictures_are_sent_whatever_notes_stand_behind_them() {
        let shot = |text: &str, data: &str| json!({ "role": "user", "content": [{ "type": "text", "text": text }, { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{data}") } }] });
        let says = |role: &str, text: &str| json!({ "role": role, "content": text });
        let step = [json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read_file", "arguments": "{}" } }] }), json!({ "role": "tool", "tool_call_id": "c1", "content": "data" })];
        let note = crate::prompt::note("Plan mode is on.");
        let sent = |parts: &[&[Value]]| latest_images(&parts.concat()).into_iter().map(|(_, data)| data).collect::<Vec<_>>();
        let (first, other) = (vec![vec![0u8, 0, 0]], vec![vec![0u8, 0, 1]]);
        let asked = [shot("<sent>Monday</sent>\nplan how to fix this screen", "AAAA"), note.clone()];
        assert_eq!(sent(&[&asked]), first);
        // Later rounds, words the user adds meanwhile, an answer the app sends back.
        let more = says("user", "<sent>Monday</sent>\nand make it blue");
        assert_eq!(sent(&[&asked, &step, &[more.clone(), note.clone()]]), first);
        assert_eq!(sent(&[&asked, &step, &[says("assistant", "Done."), crate::prompt::note("The check failed.")], &step]), first);
        // What a tool shows is newer.
        assert_eq!(sent(&[&asked, &step, &[shot("[Images returned by read_file]", "AAAB"), note.clone()]]), other);
        // An old picture does not come along with every new question.
        assert!(sent(&[&asked, &[says("assistant", "Like this."), more.clone(), note.clone()]]).is_empty());
        // A song is made of the user's words, not of the note.
        assert!(latest_words(&[more, note]).ends_with("and make it blue"));
    }

    #[test]
    fn streaming_content_and_prompt() {
        assert_eq!(partial_bridge_content("```json\n{\"content\":\"Xin ch\\u00e0o\\nb").as_deref(), Some("Xin chào\nb"));
        assert_eq!(partial_bridge_content("{\"tool_calls\":["), None);
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"x\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "data"}),
        ];
        let p = conversation_prompt("Be brief.", &msgs);
        assert!(p.starts_with("System: Be brief."));
        assert!(p.contains("Model: [Call Tool: read_file with ID c1 and Input: {\"path\":\"x\"}]"));
        assert!(p.contains("User: [Tool Result for ID c1]: data"));
        let b = bridge_prompt(&tools(), &p);
        assert!(b.contains("- name: read_file | description: Read a file | parameters: "));
        assert_eq!(thinking_level(Some("high")), 2);
        assert_eq!(thinking_level(None), 1);
    }
}
