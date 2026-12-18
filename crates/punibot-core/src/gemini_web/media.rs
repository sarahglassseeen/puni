//! Gemini Web's tools beyond chat: canvas documents, music and video, plus
//! the pieces they share (the web client's request fields, cards in the
//! answer, conversation reads, MP4 duration). A port of gemini-web-to-api's
//! `gemini_canvas.go`, `gemini_music.go` and `gemini_video.go`.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

use super::{at, int};

// ------------------------------------------------------------------ tools

/// The web tool a request runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Tool {
    #[default]
    Chat,
    Canvas,
    Music(MusicConfig),
    Video(Aspect),
}

impl Tool {
    /// Music and video are never retried (each try spends the account's quota).
    pub fn retries(&self) -> bool {
        matches!(self, Tool::Chat | Tool::Canvas)
    }
    pub fn long_running(&self) -> bool {
        matches!(self, Tool::Music(_) | Tool::Video(_))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Aspect {
    #[default]
    Landscape,
    Portrait,
}

impl Aspect {
    pub fn size(self) -> &'static str {
        match self {
            Aspect::Landscape => "1280x720",
            Aspect::Portrait => "720x1280",
        }
    }
}

/// `size` ("1280x720"…) and/or `ratio` ("16:9" | "9:16") to an aspect.
pub fn parse_aspect(size: &str, ratio: &str) -> Result<Aspect, String> {
    let from_size = match size.trim().to_lowercase().as_str() {
        "" => None,
        "1280x720" | "1920x1080" | "1792x1024" => Some(Aspect::Landscape),
        "720x1280" | "1080x1920" | "1024x1792" => Some(Aspect::Portrait),
        _ => return Err("size must be 1280x720 or 720x1280".into()),
    };
    let from_ratio = match ratio.trim() {
        "" => None,
        "16:9" => Some(Aspect::Landscape),
        "9:16" => Some(Aspect::Portrait),
        _ => return Err("aspect ratio must be 16:9 or 9:16".into()),
    };
    if let (Some(a), Some(b)) = (from_size, from_ratio) {
        if a != b {
            return Err("size and aspect ratio disagree".into());
        }
    }
    Ok(from_size.or(from_ratio).unwrap_or_default())
}

const CANVAS_SUFFIX: &str = "-canvas";
const MUSIC_SUFFIX: &str = "-music";

fn split_suffix<'a>(model: &'a str, suffix: &str) -> Option<&'a str> {
    let t = model.trim();
    (t.len() > suffix.len() && t.to_lowercase().ends_with(suffix)).then(|| &t[..t.len() - suffix.len()])
}

/// The base model and the tool its suffix asks for (`-canvas`, `-music`).
pub fn split_model(model: &str) -> (String, Tool) {
    if let Some(base) = split_suffix(model, CANVAS_SUFFIX) {
        return (base.to_string(), Tool::Canvas);
    }
    if let Some(base) = split_suffix(model, MUSIC_SUFFIX) {
        return (base.to_string(), Tool::Music(MusicConfig::default()));
    }
    (model.trim().to_string(), Tool::Chat)
}

pub fn is_music_model(model: &str) -> bool {
    split_suffix(model, MUSIC_SUFFIX).is_some()
}

/// Fields the web client sets on every tool request (inner length 99).
fn apply_web_client(inner: &mut Vec<Value>) {
    if inner.len() < 99 {
        inner.resize(99, Value::Null);
    }
    inner[30] = json!([4, 16]);
    inner[68] = json!(2);
    inner[91] = json!(0);
    inner[96] = json!(0);
    inner[98] = json!(1);
}

/// Put `options` at message[9], padding the message part to 10 fields.
fn set_message_options(inner: &mut [Value], options: Value) {
    let mut message = inner[0].as_array().cloned().unwrap_or_default();
    if message.len() < 10 {
        let short = message.len() < 2;
        message.resize(10, Value::Null);
        if short {
            message[1] = json!(0);
        }
        message[6] = json!(0);
    }
    message[9] = options;
    inner[0] = Value::Array(message);
}

/// Apply a tool to a chat request's inner array.
pub fn apply_tool(inner: Value, tool: &Tool) -> Value {
    let Value::Array(mut inner) = inner else { return inner };
    match tool {
        Tool::Chat => {}
        Tool::Canvas => {
            apply_web_client(&mut inner);
            inner[49] = json!(2);
            inner[67] = json!(0);
        }
        Tool::Music(cfg) => {
            apply_web_client(&mut inner);
            inner[45] = Value::Null;
            inner[49] = json!(21);
            inner[67] = json!(0);
            let (codes, chips) = cfg.codes();
            if !chips.is_empty() {
                let mut options = vec![Value::Null; 7];
                options[6] = if codes.is_empty() { json!([]) } else { json!([null, null, codes]) };
                set_message_options(&mut inner, Value::Array(options));
                inner[55] = json!([chips]);
            }
        }
        Tool::Video(aspect) => {
            apply_web_client(&mut inner);
            let code = if *aspect == Aspect::Portrait { 2 } else { 1 };
            let mut options = vec![Value::Null; 7];
            options[6] = json!([[null, null, null, code]]);
            set_message_options(&mut inner, Value::Array(options));
            inner[45] = Value::Null;
            inner[49] = json!(11);
            inner[55] = json!([[if code == 2 { 17 } else { 16 }]]);
        }
    }
    Value::Array(inner)
}

/// The model header for tool requests: field 8 gains the web tool flag 16.
pub fn tool_model_header(header: &str) -> Result<String, String> {
    let mut v: Vec<Value> = serde_json::from_str(header).map_err(|_| "invalid Gemini model header".to_string())?;
    if v.len() < 9 {
        return Err("invalid Gemini model header".into());
    }
    v[8] = json!([4, 5, 6, 8, 16]);
    Ok(Value::Array(v).to_string())
}

// ------------------------------------------------------------------ music options

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MusicConfig {
    /// "short" | "standard" | "" (Gemini picks).
    pub length: String,
    /// "vocals" | "instrumental" | "".
    pub vocals: String,
    pub genre: String,
}

const GENRES: &[(&str, i64)] = &[
    ("pop", 44),
    ("hip-hop", 45),
    ("rock", 46),
    ("k-pop", 40),
    ("latin", 55),
    ("electronic", 47),
    ("r&b", 48),
    ("country", 49),
    ("afrobeats", 56),
    ("reggae", 57),
    ("jazz", 50),
    ("classical", 52),
    ("folk", 54),
    ("lo-fi", 51),
    ("acoustic", 53),
    ("cinematic", 36),
    ("ambient", 68),
];

impl MusicConfig {
    /// Normalize names and aliases; `Err` names the bad field.
    pub fn validate(&mut self) -> Result<(), String> {
        let norm = |s: &str| s.trim().to_lowercase();
        self.length = norm(&self.length);
        self.vocals = norm(&self.vocals);
        self.genre = norm(&self.genre);
        let auto = |s: &mut String| {
            if s == "auto" || s == "custom" {
                s.clear();
            }
        };
        auto(&mut self.length);
        auto(&mut self.genre);
        self.vocals = match self.vocals.as_str() {
            "vocals on" | "vocal" | "with vocals" | "vocals" => "vocals".into(),
            "none" | "no vocals" | "instrumental" => "instrumental".into(),
            "auto" | "custom" | "" => String::new(),
            _ => return Err("vocals must be vocals or instrumental".into()),
        };
        if !matches!(self.length.as_str(), "" | "short" | "standard") {
            return Err("length must be short or standard".into());
        }
        if !self.genre.is_empty() && !GENRES.iter().any(|(g, _)| *g == self.genre) {
            return Err(format!("unsupported genre; use one of: {}", GENRES.iter().map(|(g, _)| *g).collect::<Vec<_>>().join(", ")));
        }
        Ok(())
    }

    /// (codes for message[9][6][2], chip ids for inner[55]).
    fn codes(&self) -> (Vec<Value>, Vec<Value>) {
        let mut codes = Vec::new();
        let mut chips = Vec::new();
        match self.length.as_str() {
            "short" => {
                codes.push(json!(4));
                chips.push(json!(42));
            }
            "standard" => {
                codes.push(json!(5));
                chips.push(json!(43));
            }
            _ => {}
        }
        let voc = match self.vocals.as_str() {
            "instrumental" => Some((1, 26)),
            "vocals" => Some((2, 27)),
            _ => None,
        };
        if let Some((code, chip)) = voc {
            if codes.is_empty() {
                codes.push(Value::Null);
            }
            codes.push(json!(code));
            chips.push(json!(chip));
        }
        if let Some((_, chip)) = GENRES.iter().find(|(g, _)| *g == self.genre) {
            chips.push(json!(chip));
        }
        (codes, chips)
    }
}

// ------------------------------------------------------------------ canvas

/// A canvas document Gemini wrote next to its answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Canvas {
    pub id: String,
    pub title: String,
    pub content: String,
    pub file_name: String,
    /// "code" | "document".
    pub kind: String,
    pub language: String,
}

impl Canvas {
    pub fn markdown(&self) -> String {
        let c = self.content.trim();
        if self.kind != "code" || c.starts_with("```") {
            return c.to_string();
        }
        format!("```{}\n{c}\n```", self.language)
    }

    /// The content without a surrounding code fence.
    pub fn source(&self) -> String {
        static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^```[^\n]*\n(.*?)\n?```$").unwrap());
        let t = self.content.trim();
        FENCE.captures(t).map(|c| c[1].to_string()).unwrap_or_else(|| t.to_string())
    }

    pub fn mime(&self) -> String {
        let lookup = |k: &str| -> Option<&'static str> {
            Some(match k {
                "html" => "text/html",
                "css" => "text/css",
                "javascript" | "js" => "text/javascript",
                "typescript" | "ts" => "text/x-typescript",
                "jsx" => "text/jsx",
                "tsx" => "text/tsx",
                "python" | "py" => "text/x-python",
                "java" => "text/x-java",
                "go" => "text/x-go",
                "c" => "text/x-c",
                "cpp" => "text/x-c++",
                "csharp" => "text/x-csharp",
                "rust" => "text/x-rust",
                "sql" => "application/sql",
                "json" => "application/json",
                "xml" => "application/xml",
                "yaml" => "application/yaml",
                "markdown" | "md" => "text/markdown",
                "shell" | "bash" => "text/x-shellscript",
                _ => return None,
            })
        };
        let ext = self.file_name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        lookup(&self.language.to_lowercase())
            .or_else(|| lookup(&ext))
            .unwrap_or(if self.kind == "document" { "text/markdown" } else { "text/plain" })
            .to_string()
    }

    /// The API's canvas file object.
    pub fn file_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        if !self.title.is_empty() {
            o.insert("title".into(), json!(self.title));
        }
        o.insert("file_name".into(), json!(if self.file_name.is_empty() { &self.id } else { &self.file_name }));
        o.insert("type".into(), json!(self.kind));
        if !self.language.is_empty() {
            o.insert("language".into(), json!(self.language));
        }
        o.insert("mime_type".into(), json!(self.mime()));
        o.insert("content".into(), json!(self.source()));
        Value::Object(o)
    }
}

/// Canvases in a candidate (`candidate[30]`).
pub fn extract_canvases(candidate: &Value) -> Vec<Canvas> {
    let mut out = Vec::new();
    for entry in candidate.get(30).and_then(Value::as_array).into_iter().flatten() {
        let Some(e) = entry.as_array().filter(|e| e.len() >= 11) else { continue };
        let Some(content) = e[4].as_str().filter(|c| !c.is_empty()) else { continue };
        let s = |i: usize| e.get(i).and_then(Value::as_str).unwrap_or("").to_string();
        let mut c = Canvas { id: s(0), title: s(2), content: content.to_string(), file_name: s(9), kind: "document".into(), language: String::new() };
        if int(&e[10]) == Some(2) {
            c.kind = "code".into();
        }
        if let Some(details) = e.get(14).and_then(Value::as_array) {
            c.language = [1, 4].iter().filter_map(|i| details.get(*i).and_then(Value::as_str)).find(|s| !s.is_empty()).unwrap_or("").to_string();
        }
        if c.language.is_empty() {
            c.language = c.file_name.rsplit_once('.').map(|(_, e)| e.to_string()).unwrap_or_default();
        }
        out.push(c);
    }
    out
}

/// Replace `…/immersive_entry_chip/N` links with canvas N's markdown.
pub fn render_canvas_placeholders(text: &str, canvases: &[Canvas]) -> String {
    static CHIP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://googleusercontent\.com/immersive_entry_chip/(\d+)").unwrap());
    if !text.contains("immersive_entry_chip") {
        return text.to_string();
    }
    CHIP.replace_all(text, |c: &regex::Captures| c[1].parse::<usize>().ok().and_then(|i| canvases.get(i)).map(Canvas::markdown).unwrap_or_default()).into_owned()
}

/// Drop `…/image_generation_content/N` placeholders.
pub fn clean_generated_text(text: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)https?://googleusercontent\.com/image_generation_content/\d+").unwrap());
    RE.replace_all(text, "").trim().to_string()
}

/// Drop `…/generated_video_content/N` placeholders.
pub fn strip_video_placeholders(text: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://googleusercontent\.com/generated_video_content/\d+").unwrap());
    RE.replace_all(text, "").trim().to_string()
}

// ------------------------------------------------------------------ audio and video cards

/// Whether `raw` is an https URL on Google's media hosts.
pub fn trusted_media_url(raw: &str) -> bool {
    reqwest::Url::parse(raw).is_ok_and(|u| super::media_url_ok(&u))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Audio {
    pub url: String,
    pub mime: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Video {
    pub url: String,
    pub thumbnail: String,
    pub mime: String,
    pub file_name: String,
    pub width: i64,
    pub height: i64,
    pub duration: f64,
    pub size_bytes: i64,
}

fn nested_urls(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| nested_urls(x, out)),
        Value::String(s) if trusted_media_url(s) => out.push(s.clone()),
        _ => {}
    }
}

fn parse_audio_item(item: &[Value]) -> Option<Audio> {
    let mime = item.iter().filter_map(Value::as_str).find(|s| s.starts_with("audio/") && !s.contains(' '))?.to_string();
    let mut urls = Vec::new();
    for v in item {
        if v.is_array() {
            nested_urls(v, &mut urls);
        }
    }
    let first = urls.first()?.clone();
    let url = urls.iter().find(|u| u.contains("/download") || u.contains("usercontent.google.com")).cloned().unwrap_or(first);
    let file_name = item.iter().filter_map(Value::as_str).find(|s| s.contains('.') && !s.contains('/') && !s.contains(' ') && s.rsplit_once('.').is_some_and(|(_, e)| !e.is_empty())).unwrap_or("").to_string();
    Some(Audio { url, mime, file_name })
}

fn walk_audio(v: &Value, depth: usize, out: &mut Vec<Audio>) {
    if depth > 12 {
        return;
    }
    match v {
        Value::Array(a) => {
            if let Some(found) = parse_audio_item(a) {
                if !out.iter().any(|x| x.url == found.url) {
                    out.push(found);
                }
                return;
            }
            a.iter().for_each(|x| walk_audio(x, depth + 1, out));
        }
        Value::Object(o) => o.values().for_each(|x| walk_audio(x, depth + 1, out)),
        _ => {}
    }
}

/// Generated audio anywhere in a candidate except its text (heuristic: an
/// array holding an "audio/…" type and a Google media URL).
pub fn extract_audio(candidate: &Value) -> Vec<Audio> {
    let mut out = Vec::new();
    for (i, f) in candidate.as_array().into_iter().flatten().enumerate() {
        if i != 1 {
            walk_audio(f, 1, &mut out);
        }
    }
    out
}

/// JSPB field `idx`: the array slot, else the trailing map's key `idx+1`.
fn jspb_field(v: &Value, idx: usize) -> &Value {
    let Some(a) = v.as_array() else { return &Value::Null };
    if let Some(x) = a.get(idx).filter(|x| !x.is_null() && !x.is_object()) {
        return x;
    }
    match a.last() {
        Some(Value::Object(m)) => m.get(&(idx + 1).to_string()).unwrap_or(&Value::Null),
        _ => &Value::Null,
    }
}

fn parse_video_item(item: &[Value]) -> Option<Video> {
    if item.len() < 8 {
        return None;
    }
    let urls = item[7].as_array().filter(|u| u.len() >= 2)?;
    let url = urls[1].as_str().filter(|u| trusted_media_url(u))?.to_string();
    let mut v = Video { url, ..Default::default() };
    v.mime = item.iter().filter_map(Value::as_str).find(|s| s.starts_with("video/")).unwrap_or("").to_string();
    if let Some(t) = urls[0].as_str().filter(|t| trusted_media_url(t)) {
        v.thumbnail = t.to_string();
    }
    v.file_name = item[2].as_str().unwrap_or("").to_string();
    for f in &item[8..] {
        match f {
            Value::Array(d) if d.len() == 3 && d[0].is_array() => {
                if let (Some(w), Some(h)) = (int(&d[1]), int(&d[2])) {
                    v.width = w;
                    v.height = h;
                }
                if let Some(t) = d[0].as_array().filter(|t| t.len() == 2) {
                    v.duration = t[0].as_f64().unwrap_or(0.0) + t[1].as_f64().unwrap_or(0.0) / 1e9;
                }
            }
            Value::Number(n) => v.size_bytes = n.as_f64().unwrap_or(0.0) as i64,
            _ => {}
        }
    }
    Some(v)
}

fn walk_video(v: &Value, out: &mut Vec<Video>) {
    if let Value::Array(a) = v {
        if let Some(found) = parse_video_item(a) {
            if !out.iter().any(|x| x.url == found.url) {
                out.push(found);
            }
            return;
        }
        a.iter().for_each(|x| walk_video(x, out));
    }
}

/// The video card of a candidate (`candidate[12]`, JSPB field 60).
pub fn extract_videos(candidate: &Value) -> Vec<Video> {
    let mut out = Vec::new();
    walk_video(jspb_field(jspb_field(candidate, 12), 59), &mut out);
    out
}

// ------------------------------------------------------------------ reading a conversation

/// The newest turn's text and candidates from an `hNvQHb` reply.
pub fn parse_conversation(body: &str) -> (String, Vec<Value>) {
    fn records(v: &Value, out: &mut Vec<Value>) {
        if let Value::Array(a) = v {
            if a.len() > 2 && a[0].as_str() == Some("wrb.fr") {
                out.push(v.clone());
                return;
            }
            a.iter().for_each(|x| records(x, out));
        }
    }
    let mut recs = Vec::new();
    for v in super::json_values(body) {
        records(&v, &mut recs);
    }
    for r in recs {
        let Some(payload) = at(&r, 2).as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) else { continue };
        for turn in at(&payload, 0).as_array().into_iter().flatten() {
            let Some(cands) = turn.get(3).and_then(|c| c.get(0)).and_then(Value::as_array).filter(|c| !c.is_empty()) else { continue };
            let text = cands.first().and_then(|c| c.get(1)).and_then(|t| t.get(0)).and_then(Value::as_str).unwrap_or("").to_string();
            return (text, cands.clone());
        }
    }
    (String::new(), Vec::new())
}

// ------------------------------------------------------------------ media errors

/// Why a music or video request produced nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaError {
    /// quota_exceeded | refused | timeout | no_video | upstream_error | download_failed | invalid_request | busy | not_found | not_ready
    pub code: String,
    pub message: String,
    pub provider_message: String,
}

impl MediaError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), provider_message: String::new() }
    }
    pub fn with_provider(mut self, text: &str) -> Self {
        self.provider_message = safe_provider_message(text);
        self
    }
    /// The HTTP status the OpenAI-style routes answer with.
    pub fn status(&self) -> u16 {
        match self.code.as_str() {
            "invalid_request" => 400,
            "not_found" => 404,
            "not_ready" => 409,
            "refused" => 422,
            "quota_exceeded" | "busy" => 429,
            "timeout" => 504,
            _ => 502,
        }
    }
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.provider_message.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{} (Gemini: {})", self.message, self.provider_message)
        }
    }
}

fn safe_provider_message(text: &str) -> String {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://\S+").unwrap());
    URL.replace_all(text, "").trim().chars().take(500).collect()
}

pub fn classify_video_reply(text: &str) -> Option<MediaError> {
    let t = text.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| t.contains(w));
    let e = if any(&["a lot of requests", "too many requests", "try again later", "try again in"]) {
        MediaError::new("quota_exceeded", "Gemini is temporarily refusing video generation (capacity); retry shortly")
    } else if any(&["limit resets", "reached your limit", "video limit", "usage limit"]) {
        MediaError::new("quota_exceeded", "Gemini video generation limit reached; wait for the limit to reset")
    } else if any(&["can't generate", "cannot generate", "can't create", "unable to generate", "can't help with"]) {
        MediaError::new("refused", "Gemini declined to generate this video")
    } else {
        return None;
    };
    Some(e.with_provider(text))
}

pub fn classify_music_reply(text: &str) -> Option<MediaError> {
    if let Some(e) = classify_video_reply(text) {
        return Some(e);
    }
    let t = text.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| t.contains(w));
    let e = if any(&["unable to synthesize", "can't create music", "cannot create music", "unable to create music"]) {
        MediaError::new("refused", "Gemini did not run its music tool for this request")
    } else if any(&["encountering an error", "something went wrong"]) {
        MediaError::new("upstream_error", "Gemini Web reported an error while creating music")
    } else {
        return None;
    };
    Some(e.with_provider(text))
}

// ------------------------------------------------------------------ MP4

pub fn is_mp4(data: &[u8]) -> bool {
    data.len() >= 12 && &data[4..8] == b"ftyp"
}

fn boxes(data: &[u8]) -> Vec<(&[u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= data.len() {
        let size32 = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        let kind: &[u8; 4] = data[i + 4..i + 8].try_into().unwrap();
        let (size, header) = match size32 {
            0 => (data.len() - i, 8),
            1 if i + 16 <= data.len() => (u64::from_be_bytes(data[i + 8..i + 16].try_into().unwrap()) as usize, 16),
            n => (n, 8),
        };
        if size < header || i + size > data.len() {
            break;
        }
        out.push((kind, &data[i + header..i + size]));
        i += size;
    }
    out
}

/// Seconds from the `moov/mvhd` box (0 when unknown).
pub fn mp4_duration(data: &[u8]) -> f64 {
    let Some((_, moov)) = boxes(data).into_iter().find(|(k, _)| *k == b"moov") else { return 0.0 };
    let Some((_, mvhd)) = boxes(moov).into_iter().find(|(k, _)| *k == b"mvhd") else { return 0.0 };
    let be32 = |o: usize| mvhd.get(o..o + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()) as f64);
    let (scale, dur) = if mvhd.first() == Some(&1) {
        (be32(20), mvhd.get(24..32).map(|b| u64::from_be_bytes(b.try_into().unwrap()) as f64))
    } else {
        (be32(12), be32(16))
    };
    match (scale, dur) {
        (Some(s), Some(d)) if s > 0.0 => d / s,
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_inner() -> Value {
        super::super::build_inner("A cat", &[], 3, "en", "R", 1)
    }

    #[test]
    fn tools_change_the_request_like_the_web_client() {
        let c = apply_tool(chat_inner(), &Tool::Canvas);
        assert_eq!((c.as_array().unwrap().len(), &c[49], &c[79], &c[30], &c[68]), (99, &json!(2), &json!(3), &json!([4, 16]), &json!(2)));
        let mut m = MusicConfig { length: "short".into(), vocals: "None".into(), genre: "Lo-Fi".into() };
        m.validate().unwrap();
        let v = apply_tool(chat_inner(), &Tool::Music(m));
        assert_eq!(v[0][9], json!([null, null, null, null, null, null, [null, null, [4, 1]]]));
        assert_eq!(v[55], json!([[42, 26, 51]]));
        assert_eq!(v[0][0], json!("A cat"));
        let v = apply_tool(chat_inner(), &Tool::Music(MusicConfig { vocals: "vocals".into(), ..Default::default() }));
        assert_eq!(v[0][9][6], json!([null, null, [null, 2]]));
        let v = apply_tool(chat_inner(), &Tool::Music(MusicConfig { genre: "pop".into(), ..Default::default() }));
        assert_eq!((&v[0][9][6], &v[55]), (&json!([]), &json!([[44]])));
        let v = apply_tool(chat_inner(), &Tool::Music(MusicConfig::default()));
        assert_eq!((&v[0], &v[55], &v[49]), (&json!(["A cat"]), &Value::Null, &json!(21)));
        let v = apply_tool(chat_inner(), &Tool::Video(Aspect::Portrait));
        assert_eq!((&v[0][9][6], &v[55], &v[67], &v[45]), (&json!([[null, null, null, 2]]), &json!([[17]]), &Value::Null, &Value::Null));
        assert!(MusicConfig { genre: "polka".into(), ..Default::default() }.validate().is_err());
        assert_eq!(tool_model_header("[1,null,null,null,\"x\",null,null,0,[4,5,6,8]]").unwrap(), "[1,null,null,null,\"x\",null,null,0,[4,5,6,8,16]]");
        assert_eq!(split_model("Gemini-Pro-CANVAS"), ("Gemini-Pro".into(), Tool::Canvas));
        assert_eq!(split_model("-canvas").1, Tool::Chat);
        assert_eq!(parse_aspect("", "9:16"), Ok(Aspect::Portrait));
        assert!(parse_aspect("1280x720", "9:16").is_err());
    }

    #[test]
    fn canvases_audio_and_video_cards() {
        let entry = json!(["c_test_index.html", null, "Simple To-Do List", null, "```html\n<html>Todo</html>\n```", null, null, null, null, "index.html", 2, null, null, null, ["```html\n<html>Todo</html>\n```", "html", null, false, true], null, true, null]);
        let mut cand = vec![Value::Null; 31];
        cand[30] = json!([entry]);
        let cs = extract_canvases(&Value::Array(cand));
        assert_eq!((cs[0].kind.as_str(), cs[0].language.as_str(), cs[0].mime().as_str(), cs[0].source().as_str()), ("code", "html", "text/html", "<html>Todo</html>"));
        let doc = Canvas { kind: "document".into(), content: "# Essay".into(), ..Default::default() };
        let code = Canvas { kind: "code".into(), language: "go".into(), content: "package main".into(), ..Default::default() };
        assert_eq!(
            render_canvas_placeholders("A\nhttp://googleusercontent.com/immersive_entry_chip/0\nhttp://googleusercontent.com/immersive_entry_chip/1\nhttp://googleusercontent.com/immersive_entry_chip/7.", &[code, doc]),
            "A\n```go\npackage main\n```\n# Essay\n."
        );

        let item = json!([null, 2, "track.mp3", null, null, "$t", null, ["https://lh3.googleusercontent.com/gg/cover", "https://contribution.usercontent.google.com/download?c=t&filename=track.mp3"], null, null, null, "audio/mpeg"]);
        let mut cand = vec![Value::Null; 13];
        cand[1] = json!(["see https://x.example/a.mp3"]);
        cand[12] = json!([{ "61": [[item]] }]);
        let a = extract_audio(&Value::Array(cand));
        assert_eq!((a[0].url.contains("/download"), a[0].mime.as_str(), a[0].file_name.as_str()), (true, "audio/mpeg", "track.mp3"));

        let video = json!([null, 2, "video.mp4", null, null, "$t", null, ["https://lh3.googleusercontent.com/gg/thumb", "https://contribution.usercontent.google.com/download?c=t&filename=video.mp4"], 2, [1, 2], null, "video/mp4", null, null, null, null, null, [[9, 999999000], 1280, 720], null, 4657944]);
        let cand = json!(["rc", ["Your video is ready!"], null, null, null, null, null, null, [2], "en", null, null, [{ "8": [], "60": [[[[video], ["A cat"]]]] }]]);
        let v = extract_videos(&cand);
        assert_eq!((v[0].width, v[0].height, v[0].size_bytes, v[0].file_name.as_str()), (1280, 720, 4657944, "video.mp4"));
        assert!((v[0].duration - 9.999999).abs() < 1e-6 && v[0].thumbnail.ends_with("thumb"));
        let bad = json!(["rc", [""], null, null, null, null, null, null, null, null, null, null, [{ "60": [[[null, 2, "v.mp4", null, null, null, null, ["https://evil.example/t", "https://evil.example/v.mp4"]]]] }]]);
        assert!(extract_videos(&bad).is_empty());

        let payload = json!([[[["c_test", "r_test"], null, [["A cat"], 2], [[cand.clone()]]]]]).to_string();
        let body = format!(")]}}'\n\n123\n{}\n", json!([["wrb.fr", "hNvQHb", payload, null, null, null, "generic"]]));
        let (text, cands) = parse_conversation(&body);
        assert_eq!((text.as_str(), cands.len()), ("Your video is ready!", 1));
    }

    #[test]
    fn replies_are_classified_and_mp4_measured() {
        assert_eq!(classify_music_reply("While I am currently unable to synthesize audio").unwrap().code, "refused");
        assert_eq!(classify_music_reply("I seem to be encountering an error.").unwrap().code, "upstream_error");
        assert_eq!(classify_video_reply("I can create more videos as soon as your limit resets.").unwrap().code, "quota_exceeded");
        assert!(classify_music_reply("Here is your lo-fi track!").is_none());
        // ftyp + moov/mvhd v0 with timescale 1000, duration 8000.
        let mut mvhd = vec![0u8; 20];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&8000u32.to_be_bytes());
        let mut mv = ((mvhd.len() + 8) as u32).to_be_bytes().to_vec();
        mv.extend_from_slice(b"mvhd");
        mv.extend_from_slice(&mvhd);
        let mut data = 16u32.to_be_bytes().to_vec();
        data.extend_from_slice(b"ftypisom\0\0\0\0");
        data.extend_from_slice(&((mv.len() + 8) as u32).to_be_bytes());
        data.extend_from_slice(b"moov");
        data.extend_from_slice(&mv);
        assert!(is_mp4(&data));
        assert_eq!(mp4_duration(&data), 8.0);
    }
}
