//! Free TTS provider: AIDO (local server or direct cloud with LevelDB JWT)
//! and pure-Rust Microsoft Edge Neural TTS v7.4.2 WebSocket with MP3 decoding
//! via `nanomp3-core`.
//!
//! Tiers (tried in order for [`synthesize`]):
//! 1. Local AIDO server (`cfg.aido_url`, default `http://127.0.0.1:8765`).
//! 2. Direct AIDO Cloud (`https://api.aidonotch.com`, overridable via
//!    `cfg.extra["aidoApiBase"]`) using a Bearer JWT read from
//!    `AIDO_ACCESS_TOKEN` / `AIDO_REFRESH_TOKEN` or AIDO's LevelDB storage.
//! 3. Direct Microsoft Edge Neural TTS WebSocket (CS64 + modified SHA-256
//!    `Sec-MS-GEC` v2 token, clock-skew retry on HTTP 403).
//!
//! All PCM output is normalized to 24 kHz mono signed 16-bit little-endian.

use crate::config::TtsConfig;
use crate::tts::{Format, Voice, SAMPLE_RATE};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use nanomp3_core::{DecodeError, Decoder, MAX_SAMPLES_PER_FRAME};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::client::ClientRequestBuilder;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

const DEFAULT_AIDO_API_BASE: &str = "https://api.aidonotch.com";
const AIDO_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const EDGE_TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const EDGE_SEC_MS_GEC_VERSION: &str = "2-143.0.3650.75";
const EDGE_WSS_BASE: &str = "wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1";
const EDGE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0";
const EDGE_ORIGIN: &str = "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold";

const WIN_EPOCH: f64 = 11_644_473_600.0;

/// Clock skew adjustment for Edge DRM, in milliseconds.
static EDGE_CLOCK_SKEW_MS: AtomicI64 = AtomicI64::new(0);

/// Health status of the free TTS tiers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreeStatus {
    pub local_server: bool,
    pub aido_token: bool,
    pub edge_ready: bool,
}

/// Curated voices supported by the free TTS provider.
pub fn free_voices() -> Vec<Voice> {
    let entries = [
        ("aido:deepgram:female", "AIDO Hoa / Sienna", "aido", "Nữ · Deepgram · Việt/Đa ngôn ngữ · Free"),
        ("aido:deepgram:male", "AIDO Minh / Jack", "aido", "Nam · Deepgram · Việt/Đa ngôn ngữ · Free"),
        ("aido:openai:nova", "AIDO Nova", "aido", "Nữ · OpenAI Nova · Free"),
        ("vi-VN-HoaiMyNeural", "Hoài My (Edge)", "edge", "Tiếng Việt · Nữ · Free không giới hạn"),
        ("vi-VN-NamMinhNeural", "Nam Minh (Edge)", "edge", "Tiếng Việt · Nam · Free không giới hạn"),
        ("en-US-JennyNeural", "Jenny (Edge)", "edge", "English · Female · Free"),
        ("en-US-AriaNeural", "Aria (Edge)", "edge", "English · Female · Free"),
        ("en-US-GuyNeural", "Guy (Edge)", "edge", "English · Male · Free"),
        ("ja-JP-NanamiNeural", "Nanami (Edge)", "edge", "Japanese · Female · Free"),
        ("ja-JP-KeitaNeural", "Keita (Edge)", "edge", "Japanese · Male · Free"),
        ("ko-KR-SunHiNeural", "SunHi (Edge)", "edge", "Korean · Female · Free"),
        ("ko-KR-InJoonNeural", "InJoon (Edge)", "edge", "Korean · Male · Free"),
        ("zh-CN-XiaoxiaoNeural", "Xiaoxiao (Edge)", "edge", "Chinese · Female · Free"),
        ("zh-CN-YunxiNeural", "Yunxi (Edge)", "edge", "Chinese · Male · Free"),
    ];
    entries
        .into_iter()
        .map(|(id, name, category, description)| Voice {
            id: id.into(),
            name: name.into(),
            category: category.into(),
            description: description.into(),
        })
        .collect()
}

/// Effective voice identifier for the free provider.
pub fn effective_voice(cfg: &TtsConfig) -> String {
    let v = cfg.free_voice.trim();
    if v.is_empty() { "aido:deepgram:female".into() } else { v.to_string() }
}

/// Effective speed multiplier for the free provider, clamped to a sensible range.
pub fn effective_speed(cfg: &TtsConfig) -> f32 {
    if cfg.free_speed.is_finite() && cfg.free_speed > 0.0 {
        cfg.free_speed.clamp(0.5, 2.0)
    } else {
        1.05
    }
}

fn aido_api_base(cfg: &TtsConfig) -> String {
    cfg.extra
        .get("aidoApiBase")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_AIDO_API_BASE)
        .trim_end_matches('/')
        .to_string()
}

fn edge_wss_base(cfg: &TtsConfig) -> String {
    cfg.extra
        .get("edgeWssUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(EDGE_WSS_BASE)
        .to_string()
}

fn now_secs_f64() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn now_secs() -> i64 {
    now_secs_f64() as i64
}

/// Detects the 2-letter speech language from the voice name or text script.
pub fn detect_lang(text: &str, voice: &str) -> &'static str {
    let vl = voice.trim().to_ascii_lowercase();
    for (prefix, code) in [("vi-", "vi"), ("en-", "en"), ("ja-", "ja"), ("ko-", "ko"), ("zh-", "zh")] {
        if vl.starts_with(prefix) {
            return code;
        }
    }
    let mut has_vi = false;
    let mut has_ja = false;
    let mut has_ko = false;
    let mut has_zh = false;
    for c in text.chars() {
        match c {
            '\u{3040}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' => has_ja = true,
            '\u{AC00}'..='\u{D7AF}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' => has_ko = true,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' => has_zh = true,
            '\u{1EA0}'..='\u{1EF9}'
            | 'ă' | 'â' | 'đ' | 'ê' | 'ô' | 'ơ' | 'ư'
            | 'Ă' | 'Â' | 'Đ' | 'Ê' | 'Ô' | 'Ơ' | 'Ư'
            | 'à' | 'á' | 'ã' | 'è' | 'é' | 'ì' | 'í' | 'ò' | 'ó' | 'õ' | 'ù' | 'ú' | 'ý'
            | 'À' | 'Á' | 'Ã' | 'È' | 'É' | 'Ì' | 'Í' | 'Ò' | 'Ó' | 'Õ' | 'Ù' | 'Ú' | 'Ý'
            | 'ĩ' | 'ũ' | 'Ĩ' | 'Ũ' => has_vi = true,
            _ => {}
        }
    }
    if has_vi {
        "vi"
    } else if has_ja {
        "ja"
    } else if has_ko {
        "ko"
    } else if has_zh {
        "zh"
    } else {
        "en"
    }
}

fn is_edge_voice_id(voice: &str) -> bool {
    !voice.starts_with("aido:") && voice.contains('-') && voice.ends_with("Neural")
}

fn edge_voice_for(voice: &str, lang: &str) -> String {
    if is_edge_voice_id(voice) {
        return voice.to_string();
    }
    let male = voice.to_ascii_lowercase().ends_with(":male") || voice.to_ascii_lowercase().contains("male");
    match (lang, male) {
        ("vi", false) => "vi-VN-HoaiMyNeural",
        ("vi", true) => "vi-VN-NamMinhNeural",
        ("en", false) => "en-US-JennyNeural",
        ("en", true) => "en-US-GuyNeural",
        ("ja", false) => "ja-JP-NanamiNeural",
        ("ja", true) => "ja-JP-KeitaNeural",
        ("ko", false) => "ko-KR-SunHiNeural",
        ("ko", true) => "ko-KR-InJoonNeural",
        ("zh", false) => "zh-CN-XiaoxiaoNeural",
        ("zh", true) => "zh-CN-YunxiNeural",
        (_, true) => "en-US-GuyNeural",
        _ => "en-US-AriaNeural",
    }
    .to_string()
}

fn aido_payload(text: &str, voice: &str, speed: f32) -> Value {
    let lang = detect_lang(text, voice);
    let speed = speed as f64;
    match voice {
        "aido:deepgram:female" => json!({
            "text": text, "lang": lang, "speed": speed,
            "provider": "deepgram", "voiceGender": "female"
        }),
        "aido:deepgram:male" => json!({
            "text": text, "lang": lang, "speed": speed,
            "provider": "deepgram", "voiceGender": "male"
        }),
        "aido:openai:nova" => json!({
            "text": text, "lang": lang, "speed": speed,
            "provider": "openai", "voice": "nova"
        }),
        other => json!({
            "text": text, "lang": lang, "speed": speed,
            "provider": "auto", "voice": other, "voiceGender": "female"
        }),
    }
}

// ---------------------------------------------------------------------------
// AIDO JWT extraction from LevelDB / env, caching and refresh
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TokenCache {
    access: Option<String>,
    refresh: Option<String>,
    access_exp: i64,
    /// Last refresh token confirmed revoked by `/api/auth/refresh` (HTTP 401/403).
    revoked_refresh: Option<String>,
}

static TOKEN_CACHE: LazyLock<Mutex<TokenCache>> = LazyLock::new(Default::default);
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Scans raw bytes for ASCII JWTs (`eyJ... . ... . ...`).
fn scan_jwts(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 10 < data.len() {
        if &data[i..i + 3] != b"eyJ" {
            i += 1;
            continue;
        }
        let mut p = i + 3;
        while p < data.len() && is_b64url_byte(data[p]) {
            p += 1;
        }
        if p == i + 3 || p >= data.len() || data[p] != b'.' {
            i += 1;
            continue;
        }
        let s2 = p + 1;
        let mut p2 = s2;
        while p2 < data.len() && is_b64url_byte(data[p2]) {
            p2 += 1;
        }
        if p2 == s2 || p2 >= data.len() || data[p2] != b'.' {
            i = p;
            continue;
        }
        let s3 = p2 + 1;
        let mut p3 = s3;
        while p3 < data.len() && is_b64url_byte(data[p3]) {
            p3 += 1;
        }
        if p3 > s3 {
            if let Ok(tok) = std::str::from_utf8(&data[i..p3]) {
                out.push(tok.to_string());
            }
            i = p3;
        } else {
            i = p2;
        }
    }
    out
}

fn jwt_payload(tok: &str) -> Option<Value> {
    let seg = tok.split('.').nth(1)?.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(seg).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Classifies JWTs into `(access, refresh)`. Access tokens have `"role"` or
/// `exp - iat <= 86400`; when multiple tokens of a kind exist, the highest `exp` wins.
fn classify_jwts(tokens: impl IntoIterator<Item = String>) -> (Option<String>, Option<String>) {
    let mut best_access: Option<(i64, String)> = None;
    let mut best_refresh: Option<(i64, String)> = None;
    for tok in tokens {
        let Some(pl) = jwt_payload(&tok) else { continue };
        let exp = pl.get("exp").and_then(Value::as_i64).unwrap_or(0);
        let iat = pl.get("iat").and_then(Value::as_i64).unwrap_or(0);
        let lifetime = exp.saturating_sub(iat);
        let is_access = pl.get("role").is_some() || (exp > 0 && iat > 0 && lifetime <= 86_400);
        if is_access {
            if best_access.as_ref().is_none_or(|(best_exp, _)| exp > *best_exp) {
                best_access = Some((exp, tok));
            }
        } else if best_refresh.as_ref().is_none_or(|(best_exp, _)| exp > *best_exp) {
            best_refresh = Some((exp, tok));
        }
    }
    (best_access.map(|(_, t)| t), best_refresh.map(|(_, t)| t))
}

fn aido_leveldb_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        let base = PathBuf::from(appdata);
        dirs.push(base.join("@aido").join("desktop").join("Local Storage").join("leveldb"));
        dirs.push(base.join("aidoNotch").join("Local Storage").join("leveldb"));
    }
    dirs
}

fn extract_tokens_from_dirs(dirs: &[PathBuf]) -> (Option<String>, Option<String>) {
    let mut found = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path: PathBuf = entry.path();
            let is_db = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("log") || e.eq_ignore_ascii_case("ldb"));
            if !is_db || !path.is_file() {
                continue;
            }
            if let Ok(data) = read_file_lossy(&path) {
                found.extend(scan_jwts(&data));
            }
        }
    }
    classify_jwts(found)
}

fn read_file_lossy(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

fn load_env_or_leveldb_tokens() -> (Option<String>, Option<String>) {
    let env_a = std::env::var("AIDO_ACCESS_TOKEN").ok().filter(|s| !s.trim().is_empty());
    let env_r = std::env::var("AIDO_REFRESH_TOKEN").ok().filter(|s| !s.trim().is_empty());
    if env_a.is_some() && env_r.is_some() {
        return (env_a, env_r);
    }
    let (lev_a, lev_r) = extract_tokens_from_dirs(&aido_leveldb_dirs());
    (env_a.or(lev_a), env_r.or(lev_r))
}

fn has_any_aido_token() -> bool {
    let now = now_secs();
    let revoked = if let Ok(c) = TOKEN_CACHE.lock() {
        if c.access.is_some() && c.access_exp - 60 > now {
            return true;
        }
        if let Some(r) = c.refresh.as_ref() {
            if c.revoked_refresh.as_deref() != Some(r.as_str()) {
                return true;
            }
        }
        c.revoked_refresh.clone()
    } else {
        None
    };
    let (a, r) = load_env_or_leveldb_tokens();
    let access_valid = a
        .as_deref()
        .and_then(jwt_payload)
        .and_then(|p| p.get("exp").and_then(Value::as_i64))
        .is_some_and(|exp| exp - 60 > now);
    let refresh_usable = r.is_some_and(|rt| revoked.as_deref() != Some(rt.as_str()));
    access_valid || refresh_usable
}

enum RefreshResult {
    Ok(String, Option<String>),
    Revoked,
    Failed,
}

async fn refresh_aido_token(http: &reqwest::Client, api_base: &str, refresh: &str) -> RefreshResult {
    let Ok(resp) = http
        .post(format!("{api_base}/api/auth/refresh"))
        .header("User-Agent", AIDO_UA)
        .header("Accept", "*/*")
        .header("Origin", "file://")
        .header("Referer", "https://aidonotch.com/")
        .json(&json!({ "refreshToken": refresh }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return RefreshResult::Failed;
    };
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return RefreshResult::Revoked;
    }
    if !(200..300).contains(&status) {
        return RefreshResult::Failed;
    }
    let Ok(v) = resp.json::<Value>().await else {
        return RefreshResult::Failed;
    };
    let Some(access) = v.get("accessToken").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string) else {
        return RefreshResult::Failed;
    };
    let new_refresh = v.get("refreshToken").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    RefreshResult::Ok(access, new_refresh)
}

async fn get_aido_access_token(http: &reqwest::Client, cfg: &TtsConfig, force_refresh: bool) -> Option<String> {
    let now = now_secs();
    if !force_refresh {
        if let Ok(c) = TOKEN_CACHE.lock() {
            if let Some(tok) = c.access.as_ref() {
                if c.access_exp - 60 > now {
                    return Some(tok.clone());
                }
            }
        }
    }
    let _guard = REFRESH_LOCK.lock().await;
    // Re-check after acquiring the lock.
    let now = now_secs();
    let prev_revoked = if let Ok(c) = TOKEN_CACHE.lock() {
        if !force_refresh {
            if let Some(tok) = c.access.as_ref() {
                if c.access_exp - 60 > now {
                    return Some(tok.clone());
                }
            }
        }
        c.revoked_refresh.clone()
    } else {
        None
    };
    let (mut access, mut refresh) = load_env_or_leveldb_tokens();
    let access_exp = access.as_deref().and_then(jwt_payload).and_then(|p| p.get("exp").and_then(Value::as_i64)).unwrap_or(0);
    let access_expired = access.is_none() || (access_exp > 0 && access_exp - 60 <= now);

    if let Some(rt) = refresh.clone() {
        if force_refresh || access_expired {
            if !force_refresh && prev_revoked.as_deref() == Some(rt.as_str()) {
                return None;
            }
            let base = aido_api_base(cfg);
            match refresh_aido_token(http, &base, &rt).await {
                RefreshResult::Ok(new_a, new_r) => {
                    access = Some(new_a);
                    if new_r.is_some() {
                        refresh = new_r;
                    }
                    if let Ok(mut c) = TOKEN_CACHE.lock() {
                        c.revoked_refresh = None;
                    }
                }
                RefreshResult::Revoked => {
                    if let Ok(mut c) = TOKEN_CACHE.lock() {
                        c.access = None;
                        c.access_exp = 0;
                        c.refresh = Some(rt.clone());
                        c.revoked_refresh = Some(rt);
                    }
                    return None;
                }
                RefreshResult::Failed => {
                    if access_expired {
                        return None;
                    }
                }
            }
        }
    } else if access_expired {
        return None;
    }

    if let Some(tok) = access.clone() {
        let exp = jwt_payload(&tok).and_then(|p| p.get("exp").and_then(Value::as_i64)).unwrap_or(now + 300);
        if exp - 60 <= now {
            return None;
        }
        if let Ok(mut c) = TOKEN_CACHE.lock() {
            c.access = Some(tok.clone());
            c.refresh = refresh;
            c.access_exp = exp;
        }
        return Some(tok);
    }
    None
}

// ---------------------------------------------------------------------------
// Audio decoding: PCM / WAV / MP3 -> 24 kHz mono i16 LE PCM
// ---------------------------------------------------------------------------

fn parse_param(ctype: &str, key: &str) -> Option<u32> {
    let lower = ctype.to_ascii_lowercase();
    for part in lower.split(';') {
        let p = part.trim();
        if let Some(val) = p.strip_prefix(&format!("{key}=")) {
            if let Ok(n) = val.trim().trim_matches('"').parse::<u32>() {
                return Some(n);
            }
        }
    }
    None
}

/// Persistent mono linear resampler to [`SAMPLE_RATE`] (24 kHz).
struct LinearResampler {
    in_rate: u32,
    pos: f64,
    prev: Option<i16>,
}

impl LinearResampler {
    fn new(in_rate: u32) -> Self {
        Self { in_rate: in_rate.max(1), pos: 0.0, prev: None }
    }

    fn set_rate(&mut self, in_rate: u32) {
        let r = in_rate.max(1);
        if r != self.in_rate {
            self.in_rate = r;
            self.pos = 0.0;
        }
    }

    fn push_mono(&mut self, samples: &[i16], out: &mut Vec<u8>) {
        if samples.is_empty() {
            return;
        }
        if self.in_rate == SAMPLE_RATE {
            out.reserve(samples.len() * 2);
            for &s in samples {
                out.extend_from_slice(&s.to_le_bytes());
            }
            self.prev = samples.last().copied();
            return;
        }
        let step = self.in_rate as f64 / SAMPLE_RATE as f64;
        let has_prev = self.prev.is_some();
        let prev = self.prev.unwrap_or(samples[0]);
        let total = samples.len() as f64;
        while self.pos < total {
            let idx = self.pos.floor() as isize;
            let frac = self.pos - idx as f64;
            let a = if idx < 0 {
                prev as f64
            } else {
                samples[idx as usize] as f64
            };
            let b_idx = idx + 1;
            let b = if b_idx < 0 {
                prev as f64
            } else if (b_idx as usize) < samples.len() {
                samples[b_idx as usize] as f64
            } else if has_prev {
                samples[samples.len() - 1] as f64
            } else {
                a
            };
            let v = (a + (b - a) * frac).round().clamp(i16::MIN as f64, i16::MAX as f64) as i16;
            out.extend_from_slice(&v.to_le_bytes());
            self.pos += step;
        }
        self.pos -= total;
        self.prev = samples.last().copied();
    }
}

fn downmix_to_mono(interleaved: &[i16], channels: usize, dst: &mut Vec<i16>) {
    dst.clear();
    if channels <= 1 {
        dst.extend_from_slice(interleaved);
        return;
    }
    dst.reserve(interleaved.len() / channels);
    for frame in interleaved.chunks_exact(channels) {
        let sum: i32 = frame.iter().map(|&s| s as i32).sum();
        dst.push((sum / channels as i32) as i16);
    }
}

/// Converts raw little-endian 16-bit PCM bytes (`in_rate`, `channels`) into 24 kHz mono i16 LE PCM.
fn pcm_to_24k_mono(data: &[u8], in_rate: u32, channels: u16) -> Vec<u8> {
    let ch = channels.max(1) as usize;
    if in_rate == SAMPLE_RATE && ch == 1 {
        let usable = data.len() & !1;
        return data[..usable].to_vec();
    }
    let samples: Vec<i16> = data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    let mut mono = Vec::new();
    downmix_to_mono(&samples, ch, &mut mono);
    let mut resampler = LinearResampler::new(in_rate);
    let mut out = Vec::new();
    resampler.push_mono(&mono, &mut out);
    out
}

/// Parses a RIFF/WAVE buffer (`fmt ` + `data` chunks) and converts to 24 kHz mono i16 LE PCM.
fn wav_to_24k_mono(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err("Invalid WAV header".into());
    }
    let mut offset = 12usize;
    let mut sample_rate = SAMPLE_RATE;
    let mut channels = 1u16;
    let mut bits = 16u16;
    let mut audio_format = 1u16;
    let mut pcm_data: Option<&[u8]> = None;
    while offset + 8 <= data.len() {
        let id = &data[offset..offset + 4];
        let size = u32::from_le_bytes([data[offset + 4], data[offset + 5], data[offset + 6], data[offset + 7]]) as usize;
        let start = offset + 8;
        let end = start.saturating_add(size).min(data.len());
        if id == b"fmt " && end - start >= 16 {
            audio_format = u16::from_le_bytes([data[start], data[start + 1]]);
            channels = u16::from_le_bytes([data[start + 2], data[start + 3]]);
            sample_rate = u32::from_le_bytes([data[start + 4], data[start + 5], data[start + 6], data[start + 7]]);
            bits = u16::from_le_bytes([data[start + 14], data[start + 15]]);
        } else if id == b"data" {
            pcm_data = Some(&data[start..end]);
            break;
        }
        offset = start.saturating_add(size + (size & 1));
    }
    let raw = pcm_data.ok_or_else(|| "WAV missing data chunk".to_string())?;
    if audio_format != 1 || bits != 16 {
        return Err(format!("Unsupported WAV format (tag={audio_format}, bits={bits})"));
    }
    Ok(pcm_to_24k_mono(raw, sample_rate, channels))
}

/// Streaming pure-Rust MP3 decoder outputting 24 kHz mono i16 LE PCM.
struct Mp3Streamer {
    dec: Decoder,
    buf: Vec<u8>,
    pcm: Vec<i16>,
    mono: Vec<i16>,
    resampler: LinearResampler,
}

impl Mp3Streamer {
    const MIN_FEED: usize = 8 * 1024;

    fn new() -> Self {
        Self {
            dec: Decoder::new(),
            buf: Vec::new(),
            pcm: vec![0i16; MAX_SAMPLES_PER_FRAME],
            mono: Vec::new(),
            resampler: LinearResampler::new(SAMPLE_RATE),
        }
    }

    fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        self.buf.extend_from_slice(chunk);
        self.drain(false, out);
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        self.drain(true, out);
    }

    fn drain(&mut self, eof: bool, out: &mut Vec<u8>) {
        while !self.buf.is_empty() && (eof || self.buf.len() >= Self::MIN_FEED) {
            let (consumed, res) = self.dec.decode::<i16>(&self.buf, &mut self.pcm);
            if consumed == 0 {
                break;
            }
            if matches!(res, Err(DecodeError::NoFrame)) && !eof {
                break;
            }
            self.buf.drain(..consumed);
            if let Ok(info) = res {
                let ch = info.channels.num() as usize;
                let total = info.samples_produced * ch;
                if total > 0 && total <= self.pcm.len() {
                    self.resampler.set_rate(info.sample_rate);
                    downmix_to_mono(&self.pcm[..total], ch, &mut self.mono);
                    self.resampler.push_mono(&self.mono, out);
                }
            }
        }
    }
}

/// Decodes a complete MP3 buffer to 24 kHz mono i16 LE PCM.
pub fn decode_mp3_to_24k_mono(mp3: &[u8]) -> Vec<u8> {
    let mut s = Mp3Streamer::new();
    let mut out = Vec::new();
    s.push(mp3, &mut out);
    s.finish(&mut out);
    out
}

fn emit_decoded_audio<F>(bytes: &[u8], ctype: &str, format: Format, on_data: &mut F) -> Result<usize, String>
where
    F: FnMut(&[u8]) -> bool,
{
    if bytes.is_empty() {
        return Err("Empty audio response".into());
    }
    let lower = ctype.to_ascii_lowercase();
    if lower.contains("json") {
        return Err("Server returned JSON instead of audio".into());
    }
    let is_wav = bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE";
    let is_pcm = lower.contains("audio/pcm") || lower.contains("application/octet-stream");
    let is_mp3 = lower.contains("mpeg") || lower.contains("mp3") || bytes.starts_with(b"ID3") || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0);

    match format {
        Format::Mp3 => {
            if is_mp3 && !is_wav && !lower.contains("audio/pcm") {
                on_data(bytes);
                Ok(bytes.len())
            } else {
                Err("Upstream returned non-MP3 audio".into())
            }
        }
        Format::Pcm => {
            let pcm = if is_wav {
                wav_to_24k_mono(bytes)?
            } else if is_pcm && !is_mp3 {
                let rate = parse_param(ctype, "rate").unwrap_or(SAMPLE_RATE);
                let channels = parse_param(ctype, "channels").unwrap_or(1) as u16;
                pcm_to_24k_mono(bytes, rate, channels)
            } else {
                decode_mp3_to_24k_mono(bytes)
            };
            if pcm.is_empty() {
                return Err("Audio decoding produced 0 PCM bytes".into());
            }
            on_data(&pcm);
            Ok(pcm.len())
        }
    }
}

// ---------------------------------------------------------------------------
// Microsoft Edge Neural TTS v7.4.2 DRM (CS64 + modified SHA-256)
// ---------------------------------------------------------------------------

const SHA256_INITIAL: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
const SHA256_STATE: [u32; 8] = [
    0xFD9FBEA2, 0x91243CE7, 0xBE499094, 0xCD2E1E0A, 0x6C006F49, 0x04BD35AB, 0xFEB0A7E4, 0x03EFFBD2,
];
const SHA256_SCHEDULE: [u32; 14] = [
    0xEB24BF9E, 0x1558691F, 0xA0C09EE2, 0x0CFA32BA, 0xA622EE8C, 0xD1DD9491, 0xC0DD25A0,
    0xF9E70AB6, 0xF0C31573, 0x7058CE4E, 0x7188E606, 0x00E5AB33, 0xD258B060, 0x72766564,
];
const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0x9BDC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];
const SHA256_ADJUSTMENT: u32 = 0xC9DC06A7;
const SHA256_SIGMA0_ADJUSTMENT: u32 = 0x059C0B80;
const SHA256_SIGMA1_ADJUSTMENT: u32 = 0x000B92C0;

const CS64_COEFFICIENTS: [(u32, u32); 14] = [
    (0xE82E91B1, 0xB32700D0),
    (0x44DE24C6, 0x88DFF51D),
    (0x3BEB65BC, 0x29514038),
    (0xC89C5933, 0xB328CBDF),
    (0x8D1EC211, 0xD405B4D5),
    (0x314EF5D5, 0x26E55F3C),
    (0xE92491B1, 0x607801C6),
    (0xF0A5B9D5, 0x82B2C1FB),
    (0x06064CF3, 0xFA51A3DA),
    (0xDA79FA60, 0x207CC464),
    (0xBED20560, 0x3C3C74F3),
    (0x89F9C9F8, 0xD2D14B61),
    (0x35FA38C6, 0xBB04A2C1),
    (0xCB49E3C6, 0xC5626167),
];
const CS64_FACTOR: u32 = 0x82893933;
const CS64_ADJUSTMENT0: u32 = 0xF2F90B1A;
const CS64_ADJUSTMENT1: u32 = 0x0B1A0000;

#[inline]
fn sigma0(v: u32) -> u32 {
    v.rotate_right(7) ^ v.rotate_right(18) ^ (v >> 3)
}

#[inline]
fn sigma1(v: u32) -> u32 {
    v.rotate_right(17) ^ v.rotate_right(19) ^ (v >> 10)
}

fn sha256_rounds(state: [u32; 8], words: &[u32; 64], first_round: usize) -> [u32; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
    for i in first_round..64 {
        let k = if first_round == 14 && i == 14 { SHA256_ADJUSTMENT } else { SHA256_ROUND_CONSTANTS[i] };
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = g ^ (e & (f ^ g));
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(k).wrapping_add(words[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) | (c & (a | b));
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    [a, b, c, d, e, f, g, h]
}

fn expand_sha256_schedule(words: &mut [u32; 64], first_word: usize) {
    for i in first_word..64 {
        words[i] = sigma1(words[i - 2])
            .wrapping_add(words[i - 7])
            .wrapping_add(sigma0(words[i - 15]))
            .wrapping_add(words[i - 16]);
    }
}

fn sha256_init(data: &[u8]) -> [u32; 8] {
    let mut words = [0u32; 64];
    words[14] = ((data[0] as u32) << 16) | ((data[1] as u32) << 8) | (data[2] as u32);
    words[15] = u32::from_be_bytes([data[3], data[4], data[5], data[6]]);
    for i in 16..30 {
        let mut value = SHA256_SCHEDULE[i - 16];
        if i - 2 >= 14 {
            let s1 = sigma1(words[i - 2]);
            value = value.wrapping_add(if i == 16 { s1 ^ SHA256_SIGMA1_ADJUSTMENT } else { s1 });
        }
        if i - 7 >= 14 {
            value = value.wrapping_add(words[i - 7]);
        }
        if i - 15 >= 14 {
            let s0 = sigma0(words[i - 15]);
            value = value.wrapping_add(if i == 29 { s0 ^ SHA256_SIGMA0_ADJUSTMENT } else { s0 });
        }
        words[i] = value;
    }
    words[30] = sigma1(words[28])
        .wrapping_add(words[23])
        .wrapping_add(sigma0(words[15]))
        .wrapping_add(words[14])
        .wrapping_add(SHA256_ADJUSTMENT)
        .wrapping_sub(SHA256_ROUND_CONSTANTS[14]);
    expand_sha256_schedule(&mut words, 31);
    let working = sha256_rounds(SHA256_STATE, &words, 14);
    let mut out = [0u32; 8];
    for i in 0..8 {
        out[i] = SHA256_INITIAL[i].wrapping_add(working[i]);
    }
    out
}

fn edge_sha256_digest(data: &[u8]) -> [u8; 32] {
    let length = 57 + data.len();
    let pad_zeros = (55isize - (length as isize)).rem_euclid(64) as usize;
    let mut padded = Vec::with_capacity(data.len() - 7 + 1 + pad_zeros + 8);
    padded.extend_from_slice(&data[7..]);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zeros, 0);
    padded.extend_from_slice(&((length as u64) * 8).to_be_bytes());
    let mut state = sha256_init(&data[..7]);
    for chunk in padded.chunks_exact(64) {
        let mut words = [0u32; 64];
        for i in 0..16 {
            words[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        expand_sha256_schedule(&mut words, 16);
        let working = sha256_rounds(state, &words, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
    }
    let mut out = [0u8; 32];
    for (i, w) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
    out
}

fn words_le4_even(data: &[u8]) -> Vec<u32> {
    let pad = (4 - (data.len() % 4)) % 4;
    let mut buf = Vec::with_capacity(data.len() + pad + 4);
    buf.extend_from_slice(data);
    buf.resize(buf.len() + pad, 0);
    let mut words: Vec<u32> = buf.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    if words.len() % 2 != 0 {
        words.push(0);
    }
    words
}

fn edge_cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) | 1;
    let key_b = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) | 1;
    let factors = [key_a.wrapping_mul(CS64_FACTOR), key_b.wrapping_mul(CS64_FACTOR)];
    let mut terms = Vec::with_capacity(32);
    let mut offsets = Vec::with_capacity(32);
    for (i, &(coeff, offset)) in CS64_COEFFICIENTS.iter().enumerate() {
        terms.push(coeff.wrapping_mul(factors[i % 2]));
        offsets.push(offset);
    }
    let mut prefixed = Vec::with_capacity(1 + data.len());
    prefixed.push(0);
    prefixed.extend_from_slice(data);
    for (i, word) in words_le4_even(&prefixed).into_iter().enumerate() {
        let mut term = word.wrapping_mul(if i % 2 == 0 { key_a } else { key_b });
        let mut offset = word.rotate_left(16).wrapping_mul(if i % 2 == 0 { 0xEF0569FB } else { 0xC31713DB });
        if i == 0 {
            term = term.wrapping_add(CS64_ADJUSTMENT0.wrapping_mul(factors[0]));
            offset = offset.wrapping_add(CS64_ADJUSTMENT1);
        }
        terms.push(term);
        offsets.push(offset);
    }
    let (mut swap_acc, mut swap_last, mut state, mut acc) = (0u32, 0u32, 0u32, 0u32);
    for i in (0..terms.len()).step_by(2) {
        let (x, y) = (terms[i], terms[i + 1]);
        let t = offsets[i].wrapping_add(x).rotate_left(16);
        let q = t.wrapping_mul(0x76F50F34);
        swap_acc = swap_acc.wrapping_add(q.rotate_left(16).wrapping_mul(0xC3EFEA97).wrapping_add(q));
        let t = offsets[i + 1].wrapping_add(y).rotate_left(16);
        let q = t.wrapping_mul(0x1881CE3C);
        swap_last = q.rotate_left(16).wrapping_mul(0x35BD1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        state = state.rotate_left(16).wrapping_mul(0xCF98B111);
        state = state.rotate_left(16).wrapping_mul(0x87085B9F);
        state = state.rotate_left(16).wrapping_mul(0x12CEB96D);
        state = state.rotate_left(16).wrapping_mul(0x257E1D83);
        acc = acc.wrapping_add(state);
        let t = state.wrapping_mul(key_b).wrapping_add(y);
        let t = t.rotate_left(16).wrapping_mul(0xA27416F5);
        let t = t.rotate_left(16).wrapping_mul(0xD38396FF);
        state = t.rotate_left(16).wrapping_mul(0x7C932B89).rotate_left(16).wrapping_mul(0xBFA49F69);
        acc = acc.wrapping_add(state);
    }
    (swap_last ^ state, swap_acc ^ acc)
}

fn hex_upper(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Generates an Edge TTS v7.4.2 `Sec-MS-GEC` v2 token for a given Unix timestamp.
pub fn generate_sec_ms_gec_v2(unix_timestamp: f64) -> String {
    let mut ticks = unix_timestamp + WIN_EPOCH;
    ticks -= ticks % 300.0;
    ticks *= 1e7;
    let payload = format!("{ticks:.0}{EDGE_TRUSTED_CLIENT_TOKEN}");
    let digest = edge_sha256_digest(payload.as_bytes());
    let (cs_a, cs_b) = edge_cs64_digest(payload.as_bytes(), &digest);
    let mut cs_bytes = [0u8; 8];
    cs_bytes[0..4].copy_from_slice(&cs_a.to_le_bytes());
    cs_bytes[4..8].copy_from_slice(&cs_b.to_le_bytes());
    format!("{}-{}", hex_upper(&cs_bytes), hex_upper(&digest))
}

fn edge_unix_timestamp() -> f64 {
    now_secs_f64() + (EDGE_CLOCK_SKEW_MS.load(Ordering::Relaxed) as f64 / 1000.0)
}

fn adjust_edge_clock_skew(date_header: &str) -> bool {
    let Ok(dt) = chrono::DateTime::parse_from_rfc2822(date_header.trim()) else {
        return false;
    };
    let server_ms = dt.timestamp_millis();
    let client_ms = (edge_unix_timestamp() * 1000.0).round() as i64;
    let delta_ms = server_ms - client_ms;
    EDGE_CLOCK_SKEW_MS.fetch_add(delta_ms, Ordering::Relaxed);
    true
}

fn edge_date_string() -> String {
    chrono::Utc::now().format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)").to_string()
}

fn strip_incompatible_chars(text: &str) -> String {
    text.chars()
        .map(|c| {
            let code = c as u32;
            if matches!(code, 0..=8 | 11..=12 | 14..=31) { ' ' } else { c }
        })
        .collect()
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in strip_incompatible_chars(text).chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn edge_rate(speed: f32) -> String {
    let pct = ((speed - 1.0) * 100.0).round() as i32;
    format!("{pct:+}%")
}

fn edge_connect_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn edge_muid() -> String {
    uuid::Uuid::new_v4().simple().to_string().to_ascii_uppercase()
}

async fn edge_tts_once<F>(cfg: &TtsConfig, text: &str, edge_voice: &str, speed: f32, format: Format, on_data: &mut F) -> Result<usize, (bool, String)>
where
    F: FnMut(&[u8]) -> bool + Send,
{
    let conn_id = edge_connect_id();
    let gec = generate_sec_ms_gec_v2(edge_unix_timestamp());
    let base = edge_wss_base(cfg);
    let sep = if base.contains('?') { '&' } else { '?' };
    let url = format!(
        "{base}{sep}TrustedClientToken={EDGE_TRUSTED_CLIENT_TOKEN}&ConnectionId={conn_id}&Sec-MS-GEC={gec}&Sec-MS-GEC-Version={EDGE_SEC_MS_GEC_VERSION}"
    );
    let uri: Uri = url.parse().map_err(|e| (false, format!("Edge TTS URL: {e}")))?;
    let req = ClientRequestBuilder::new(uri)
        .with_header("User-Agent", EDGE_UA)
        .with_header("Origin", EDGE_ORIGIN)
        .with_header("Pragma", "no-cache")
        .with_header("Cache-Control", "no-cache")
        .with_header("Accept-Language", "en-US,en;q=0.9")
        .with_header("Cookie", format!("muid={};", edge_muid()));

    let (ws, _) = match tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(req)).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(WsError::Http(resp))) => {
            let status = resp.status().as_u16();
            if status == 403 {
                if let Some(date) = resp.headers().get("date").and_then(|v| v.to_str().ok()) {
                    if adjust_edge_clock_skew(date) {
                        return Err((true, "Edge TTS clock skew adjusted; retrying".into()));
                    }
                }
            }
            return Err((false, format!("Edge TTS handshake HTTP {status}")));
        }
        Ok(Err(e)) => return Err((false, format!("Edge TTS connect: {e}"))),
        Err(_) => return Err((false, "Edge TTS connect timed out".into())),
    };

    let (mut write, mut read) = ws.split();
    let config_msg = format!(
        "X-Timestamp:{}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n\
        {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"false\"}},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n",
        edge_date_string()
    );
    write.send(Message::text(config_msg)).await.map_err(|e| (false, format!("Edge TTS send config: {e}")))?;

    let ssml = format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='en-US'>\
         <voice name='{edge_voice}'><prosody pitch='+0Hz' rate='{}' volume='+0%'>{}</prosody></voice></speak>",
        edge_rate(speed),
        xml_escape(text)
    );
    let ssml_msg = format!(
        "X-RequestId:{}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{}Z\r\nPath:ssml\r\n\r\n{ssml}",
        edge_connect_id(),
        edge_date_string()
    );
    write.send(Message::text(ssml_msg)).await.map_err(|e| (false, format!("Edge TTS send SSML: {e}")))?;

    let mut total = 0usize;
    let mut streamer = (format == Format::Pcm).then(Mp3Streamer::new);
    let mut pcm_buf = Vec::new();
    let mut stopped = false;

    let read_result = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(item) = read.next().await {
            let msg = match item {
                Ok(m) => m,
                Err(e) => return Err(format!("Edge TTS stream: {e}")),
            };
            match msg {
                Message::Binary(data) => {
                    if data.len() < 2 {
                        continue;
                    }
                    let hdr_len = u16::from_be_bytes([data[0], data[1]]) as usize;
                    if data.len() < 2 + hdr_len {
                        continue;
                    }
                    let hdr = &data[2..2 + hdr_len];
                    if !hdr.windows(10).any(|w| w == b"Path:audio") {
                        continue;
                    }
                    let audio = &data[2 + hdr_len..];
                    if audio.is_empty() {
                        continue;
                    }
                    if let Some(s) = streamer.as_mut() {
                        pcm_buf.clear();
                        s.push(audio, &mut pcm_buf);
                        if !pcm_buf.is_empty() {
                            total += pcm_buf.len();
                            if !on_data(&pcm_buf) {
                                stopped = true;
                                break;
                            }
                        }
                    } else {
                        total += audio.len();
                        if !on_data(audio) {
                            stopped = true;
                            break;
                        }
                    }
                }
                Message::Text(txt) => {
                    if txt.contains("Path:turn.end") {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        Ok(())
    })
    .await;

    let _ = write.close().await;
    match read_result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            if total == 0 {
                return Err((false, e));
            }
        }
        Err(_) => {
            if total == 0 {
                return Err((false, "Edge TTS stream timed out".into()));
            }
        }
    }

    if !stopped {
        if let Some(s) = streamer.as_mut() {
            pcm_buf.clear();
            s.finish(&mut pcm_buf);
            if !pcm_buf.is_empty() {
                total += pcm_buf.len();
                on_data(&pcm_buf);
            }
        }
    }

    if total == 0 {
        return Err((false, "Edge TTS returned no audio".into()));
    }
    Ok(total)
}

async fn edge_tts_synthesize<F>(cfg: &TtsConfig, text: &str, voice: &str, speed: f32, format: Format, on_data: &mut F) -> Result<usize, String>
where
    F: FnMut(&[u8]) -> bool + Send,
{
    let lang = detect_lang(text, voice);
    let edge_voice = edge_voice_for(voice, lang);
    let mut last_err = String::new();
    let mut skew_retried = false;
    let mut attempt = 0usize;
    // Microsoft Edge occasionally drops a connection before audio (1006 / 10054);
    // retrying on a fresh ConnectionId + muid safely recovers before emitting any bytes.
    while attempt < 3 {
        match edge_tts_once(cfg, text, &edge_voice, speed, format, on_data).await {
            Ok(n) => return Ok(n),
            Err((true, e)) if !skew_retried => {
                skew_retried = true;
                last_err = e;
            }
            Err((_, e)) => {
                last_err = e;
                attempt += 1;
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                }
            }
        }
    }
    Err(last_err)
}

// ---------------------------------------------------------------------------
// Tier 1 (Local AIDO) & Tier 2 (Direct AIDO Cloud)
// ---------------------------------------------------------------------------

async fn try_local_aido<F>(cfg: &TtsConfig, text: &str, voice: &str, speed: f32, format: Format, on_data: &mut F) -> Result<usize, String>
where
    F: FnMut(&[u8]) -> bool + Send,
{
    let base = cfg.aido_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("local AIDO url disabled".into());
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("local AIDO client: {e}"))?;
    let resp = client
        .post(format!("{base}/api/tts/stream"))
        .json(&aido_payload(text, voice, speed))
        .send()
        .await
        .map_err(|e| format!("local AIDO: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("local AIDO HTTP {}", resp.status().as_u16()));
    }
    let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes = resp.bytes().await.map_err(|e| format!("local AIDO body: {e}"))?;
    emit_decoded_audio(&bytes, &ctype, format, on_data)
}

async fn try_cloud_aido<F>(http: &reqwest::Client, cfg: &TtsConfig, text: &str, voice: &str, speed: f32, format: Format, on_data: &mut F) -> Result<usize, String>
where
    F: FnMut(&[u8]) -> bool + Send,
{
    let base = aido_api_base(cfg);
    let url = format!("{base}/api/tts/stream");
    let payload = aido_payload(text, voice, speed);
    let mut tok = get_aido_access_token(http, cfg, false).await.ok_or_else(|| "no AIDO token".to_string())?;
    for attempt in 0..2 {
        let resp = http
            .post(&url)
            .bearer_auth(&tok)
            .header("User-Agent", AIDO_UA)
            .header("Accept", "*/*")
            .header("Origin", "file://")
            .header("Referer", "https://aidonotch.com/")
            .json(&payload)
            .timeout(Duration::from_secs(45))
            .send()
            .await
            .map_err(|e| format!("AIDO cloud: {e}"))?;
        let status = resp.status().as_u16();
        if status == 401 && attempt == 0 {
            if let Some(new_tok) = get_aido_access_token(http, cfg, true).await {
                tok = new_tok;
                continue;
            }
        }
        if !(200..300).contains(&status) {
            return Err(format!("AIDO cloud HTTP {status}"));
        }
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let bytes = resp.bytes().await.map_err(|e| format!("AIDO cloud body: {e}"))?;
        return emit_decoded_audio(&bytes, &ctype, format, on_data);
    }
    Err("AIDO cloud auth failed".into())
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Checks availability of each free TTS tier without synthesizing audio.
pub async fn free_status(_http: &reqwest::Client, cfg: &TtsConfig) -> FreeStatus {
    let base = cfg.aido_url.trim().trim_end_matches('/');
    let local_server = if base.is_empty() {
        false
    } else {
        // Use a no_proxy client with a 3.5s budget because aido_voice_server.py checks
        // token refresh on /api/health synchronously.
        match reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_millis(3500))
            .build()
        {
            Ok(c) => c.get(format!("{base}/api/health")).send().await.is_ok_and(|r| r.status().is_success()),
            Err(_) => false,
        }
    };
    let aido_token = has_any_aido_token();
    FreeStatus { local_server, aido_token, edge_ready: true }
}

/// Synthesizes `text` via Tier 1 (local AIDO) -> Tier 2 (direct AIDO Cloud)
/// -> Tier 3 (pure-Rust Microsoft Edge Neural TTS).
pub async fn synthesize<F>(http: &reqwest::Client, cfg: &TtsConfig, text: &str, format: Format, mut on_data: F) -> Result<usize, String>
where
    F: FnMut(&[u8]) -> bool + Send,
{
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    let voice = effective_voice(cfg);
    let speed = effective_speed(cfg);
    let skip_local = cfg.extra.get("freeSkipLocal").and_then(Value::as_bool).unwrap_or(false);
    let skip_cloud = cfg.extra.get("freeSkipCloud").and_then(Value::as_bool).unwrap_or(false);
    let prefer_edge = is_edge_voice_id(&voice);
    let mut errs = Vec::new();

    if !prefer_edge {
        if !skip_local && !cfg.aido_url.trim().is_empty() {
            match try_local_aido(cfg, text, &voice, speed, format, &mut on_data).await {
                Ok(n) => return Ok(n),
                Err(e) => errs.push(e),
            }
        }
        if !skip_cloud {
            match try_cloud_aido(http, cfg, text, &voice, speed, format, &mut on_data).await {
                Ok(n) => return Ok(n),
                Err(e) => errs.push(e),
            }
        }
    }

    match edge_tts_synthesize(cfg, text, &voice, speed, format, &mut on_data).await {
        Ok(n) => Ok(n),
        Err(e) => {
            errs.push(e);
            Err(format!("Free TTS failed: {}", errs.join(" | ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_drm_v2_golden_vectors() {
        assert_eq!(
            generate_sec_ms_gec_v2(1_700_000_000.0),
            "2CD23A2CA0B2595A-F3C846C370E05F9CC83ACC5F995C5F5D87A4D0F14CE8936A0F902E64099E38A2"
        );
        assert_eq!(
            generate_sec_ms_gec_v2(1_797_686_400.0),
            "02D8D02B366B3154-B874C1005D3202E5E1847694DD3061EAAFBABEF1005B15F00C23EE4F7751023F"
        );
    }

    #[test]
    fn detects_languages_from_voice_and_script() {
        assert_eq!(detect_lang("hello", "vi-VN-HoaiMyNeural"), "vi");
        assert_eq!(detect_lang("hello", "en-US-JennyNeural"), "en");
        assert_eq!(detect_lang("hello", "ja-JP-NanamiNeural"), "ja");
        assert_eq!(detect_lang("hello", "ko-KR-SunHiNeural"), "ko");
        assert_eq!(detect_lang("hello", "zh-CN-XiaoxiaoNeural"), "zh");
        assert_eq!(detect_lang("Xin chào bạn, hôm nay trời đẹp quá!", "aido:deepgram:female"), "vi");
        assert_eq!(detect_lang("こんにちは世界", "aido:deepgram:female"), "ja");
        assert_eq!(detect_lang("안녕하세요", "aido:deepgram:female"), "ko");
        assert_eq!(detect_lang("你好世界", "aido:deepgram:female"), "zh");
        assert_eq!(detect_lang("Hello world!", "aido:deepgram:female"), "en");
    }

    fn make_fake_jwt(payload: Value) -> String {
        let h = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{h}.{p}.sig")
    }

    #[test]
    fn classifies_access_and_refresh_jwts() {
        let older_access = make_fake_jwt(json!({"sub": "u", "iat": 1000, "exp": 4600, "role": "user"}));
        let newer_access = make_fake_jwt(json!({"sub": "u", "iat": 2000, "exp": 9200}));
        let refresh = make_fake_jwt(json!({"sub": "u", "iat": 1000, "exp": 1000 + 30 * 86_400}));
        let blob = format!("junk\0{}\0{}\0{}\0end", older_access, refresh, newer_access);
        let scanned = scan_jwts(blob.as_bytes());
        assert_eq!(scanned.len(), 3);
        let (acc, ref_tok) = classify_jwts(scanned);
        assert_eq!(acc.as_deref(), Some(newer_access.as_str()));
        assert_eq!(ref_tok.as_deref(), Some(refresh.as_str()));
    }

    #[test]
    fn resamples_pcm_and_parses_wav() {
        let src: Vec<i16> = (0..1600).map(|i| ((i as f32 * 0.1).sin() * 10_000.0) as i16).collect();
        let stereo_16k: Vec<u8> = src.iter().flat_map(|&s| [s.to_le_bytes(), s.to_le_bytes()].concat()).collect();
        let out = pcm_to_24k_mono(&stereo_16k, 16_000, 2);
        // 1600 samples at 16 kHz => ~2400 samples at 24 kHz => ~4800 bytes.
        assert!(out.len() >= 4700 && out.len() <= 4900, "got {}", out.len());

        // Same buffer wrapped as RIFF/WAVE.
        let data_len = stereo_16k.len() as u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&(16_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(&stereo_16k);
        let decoded = wav_to_24k_mono(&wav).unwrap();
        assert_eq!(decoded, out);
    }

    #[test]
    fn decodes_minimal_mpeg2_layer3_frames_to_pcm() {
        // MPEG-2 Layer III, 48 kbps, 24 kHz, mono => 144 bytes per frame, 576 samples/frame.
        // Header: 0xFF 0xF3 0x64 0xC4 (sync=0x7FF, ver=MPEG2, layer=3, no CRC, br=48k, sr=24k, pad=0, mono).
        let mut mp3 = Vec::new();
        for _ in 0..8 {
            let mut frame = vec![0u8; 144];
            frame[0] = 0xFF;
            frame[1] = 0xF3;
            frame[2] = 0x64;
            frame[3] = 0xC4;
            mp3.extend_from_slice(&frame);
        }
        let pcm = decode_mp3_to_24k_mono(&mp3);
        assert!(pcm.len() >= 576 * 2 * 4, "expected decoded PCM bytes, got {}", pcm.len());
    }

    #[test]
    fn xml_escapes_and_strips_control_chars() {
        let s = xml_escape("a\x0b<b>&'\"");
        assert_eq!(s, "a &lt;b&gt;&amp;&apos;&quot;");
        assert_eq!(edge_rate(1.05), "+5%");
        assert_eq!(edge_rate(0.8), "-20%");
    }
}
