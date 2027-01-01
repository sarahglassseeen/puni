//! A local HTTP API in front of Gemini Web, the Rust counterpart of
//! gemini-web-to-api's server: OpenAI (`/openai/v1`, also bare `/v1`),
//! Claude (`/claude/v1`, bare `/v1/messages`) and Gemini (`/gemini/v1beta`,
//! bare `/v1beta`) protocols, image, music and video generation, deep
//! research, and `/admin/cookies` for pushing fresh cookies.
//!
//! It uses the `gemini_web` provider's settings (cookie, account slot,
//! proxy). Its own settings live in `config.json` under `geminiApi`
//! ([`Settings`]); [`sync`] starts, restarts or stops it after a change.
//! Unlike the Go server, an `apiKey` may be required on every route.

pub mod http;
mod claude;
mod common;
mod gemini;
mod jobs;
mod openai;
mod research;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::gemini_web as gw;
use crate::state::AppState;
use http::{Reply, Request};

pub const DEFAULT_PORT: u16 = 4981;
/// Bodies over this are refused (base64 images and files fit).
const MAX_BODY: usize = 32 << 20;

/// `geminiApi` in config.json.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    /// Required on every route when set (Bearer, `x-api-key`, `x-goog-api-key` or `?key=`).
    pub api_key: String,
    /// Enables `/admin/cookies` (Bearer).
    pub admin_key: String,
    /// Requests per minute per client address; 0 = no limit.
    pub rate_limit: u32,
    pub video_timeout_minutes: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: false, host: "127.0.0.1".into(), port: DEFAULT_PORT, api_key: String::new(), admin_key: String::new(), rate_limit: 0, video_timeout_minutes: 10 }
    }
}

impl Settings {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        let d = Self::default();
        let Some(v) = cfg.extra.get("geminiApi").filter(|v| v.is_object()) else { return d };
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(|s| s.trim().to_string());
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.trim().parse().ok())));
        Self {
            enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            host: s("host").filter(|h| !h.is_empty()).unwrap_or(d.host),
            // 0: any free port (tests).
            port: n("port").filter(|p| *p <= 65535).map(|p| p as u16).unwrap_or(d.port),
            api_key: s("apiKey").unwrap_or_default(),
            admin_key: s("adminKey").unwrap_or_default(),
            rate_limit: n("rateLimitPerMinute").unwrap_or(0) as u32,
            video_timeout_minutes: n("videoTimeoutMinutes").filter(|m| *m > 0).unwrap_or(10).min(60),
        }
    }

    /// Store into `cfg.extra["geminiApi"]`, keeping keys this build does not know.
    pub fn write(&self, cfg: &mut crate::config::Config) {
        let mut o = cfg.extra.get("geminiApi").and_then(Value::as_object).cloned().unwrap_or_default();
        o.insert("enabled".into(), json!(self.enabled));
        o.insert("host".into(), json!(self.host));
        o.insert("port".into(), json!(self.port));
        o.insert("apiKey".into(), json!(self.api_key));
        o.insert("adminKey".into(), json!(self.admin_key));
        o.insert("rateLimitPerMinute".into(), json!(self.rate_limit));
        o.insert("videoTimeoutMinutes".into(), json!(self.video_timeout_minutes));
        cfg.extra.insert("geminiApi".into(), Value::Object(o));
    }

    /// The address clients use.
    pub fn base_url(&self) -> String {
        address(&self.host, self.port)
    }

    /// The address in links for whoever sent `req`. Of a server that is open to
    /// the network the settings do not know how others reach this PC; the client
    /// does, and says so.
    fn address_for(&self, req: &Request) -> String {
        let host = self.host.trim_matches(['[', ']']);
        let open = !host.eq_ignore_ascii_case("localhost") && !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        match req.header("host").map(str::trim).filter(|h| open && plain_host(h)) {
            Some(asked) => format!("http://{asked}"),
            None => self.base_url(),
        }
    }
}

/// `http://host:port` for a client on this PC, also where `host` stands for all
/// of its addresses.
pub fn address(host: &str, port: impl std::fmt::Display) -> String {
    let host = host.trim().trim_matches(['[', ']']);
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) if ip.is_unspecified() => format!("http://127.0.0.1:{port}"),
        // (Windows takes no IPv4 calls there.)
        Ok(IpAddr::V6(ip)) if ip.is_unspecified() => format!("http://[::1]:{port}"),
        Ok(IpAddr::V6(_)) => format!("http://[{host}]:{port}"),
        _ => format!("http://{host}:{port}"),
    }
}

/// A name or an address, with a port or without, and nothing else: it becomes a
/// part of links.
fn plain_host(asked: &str) -> bool {
    let (good, port) = match asked.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or((false, ""), |(ip, port)| (ip.parse::<std::net::Ipv6Addr>().is_ok(), port)),
        None => {
            let (name, port) = asked.split_at(asked.find(':').unwrap_or(asked.len()));
            (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)), port)
        }
    };
    let number = |p: &str| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok();
    good && (port.is_empty() || port.strip_prefix(':').is_some_and(number))
}

/// A random key for the API or admin routes.
pub fn new_key() -> String {
    let mut b = [0u8; 20];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    format!("pk-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// What the Settings page shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// The listening address while running.
    pub running: Option<String>,
    pub error: Option<String>,
}

struct Running {
    settings: Settings,
    stop: tokio::sync::oneshot::Sender<()>,
}

static SERVER: LazyLock<tokio::sync::Mutex<Option<Running>>> = LazyLock::new(Default::default);
static STATUS: LazyLock<std::sync::Mutex<Status>> = LazyLock::new(Default::default);

pub fn status() -> Status {
    STATUS.lock().map(|s| s.clone()).unwrap_or_default()
}

fn set_status(s: Status) {
    if let Ok(mut g) = STATUS.lock() {
        *g = s;
    }
}

/// Start, restart or stop the server to match the config.
pub async fn sync(state: &Arc<AppState>) {
    let settings = Settings::from_config(&*state.config.read().await);
    let mut server = SERVER.lock().await;
    if server.as_ref().is_some_and(|r| r.settings == settings) {
        return;
    }
    if let Some(old) = server.take() {
        let _ = old.stop.send(());
        // Let the listener close before binding the port again.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if !settings.enabled {
        set_status(Status::default());
        return;
    }
    let listener = match http::bind(&settings.host, settings.port).await {
        Ok(l) => l,
        Err(e) => {
            set_status(Status { running: None, error: Some(e) });
            return;
        }
    };
    let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| format!("{}:{}", settings.host, settings.port));
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let api = Arc::new(Api { state: state.clone(), settings: settings.clone(), limiter: std::sync::Mutex::new(HashMap::new()), client: tokio::sync::Mutex::new(None) });
    tokio::spawn(http::serve(
        listener,
        MAX_BODY,
        true,
        move |req: Request| {
            let api = api.clone();
            async move { api.handle(req).await }
        },
        async {
            let _ = stop_rx.await;
        },
    ));
    set_status(Status { running: Some(addr), error: None });
    *server = Some(Running { settings, stop });
}

/// One running server's shared state.
pub(crate) struct Api {
    pub state: Arc<AppState>,
    pub settings: Settings,
    limiter: std::sync::Mutex<HashMap<String, (Instant, u32)>>,
    /// The Gemini Web client, rebuilt when the provider's settings change.
    client: tokio::sync::Mutex<Option<(String, gw::Client)>>,
}

/// Which protocol a route speaks (for its error format).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Proto {
    OpenAi,
    Claude,
    Gemini,
}

/// An error in the protocol's shape.
pub(crate) fn error(proto: Proto, status: u16, kind: &str, message: &str) -> Reply {
    match proto {
        Proto::Claude => Reply::json(status, &json!({ "type": "error", "error": { "type": kind, "message": message } })),
        _ => Reply::json(status, &json!({ "error": { "message": message, "type": kind } })),
    }
}

/// A provider error as (status, type).
pub(crate) fn provider_status(e: &crate::providers::ProviderError, proto: Proto) -> (u16, &'static str) {
    use crate::providers::ErrorKind as K;
    let claude = proto == Proto::Claude;
    match e.kind {
        K::BadRequest | K::Overflow | K::OutputCap | K::Refused => (400, "invalid_request_error"),
        K::TooLarge => (413, "invalid_request_error"),
        K::NoModel => (404, if claude { "not_found_error" } else { "invalid_request_error" }),
        K::NoApiKey | K::Auth => (503, if claude { "overloaded_error" } else { "service_unavailable" }),
        K::RateLimited | K::Quota => (429, "rate_limit_error"),
        K::Timeout => (504, "api_error"),
        K::Cancelled => (499, "api_error"),
        K::Network | K::Server => (502, "api_error"),
        K::Other => (500, "api_error"),
    }
}

pub(crate) fn provider_error(proto: Proto, e: &crate::providers::ProviderError) -> Reply {
    let (status, kind) = provider_status(e, proto);
    error(proto, status, kind, &e.message)
}

/// A name or an address that belongs to this PC or its network: no page of the
/// web comes from there.
fn at_home(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.segments()[0] & 0xfe00 == 0xfc00 || ip.segments()[0] & 0xffc0 == 0xfe80,
        Err(_) => !h.contains('.') || [".localhost", ".local", ".internal", ".lan", ".home.arpa"].iter().any(|s| h.ends_with(s)),
    }
}

/// Whether a web page sent this, which any page can do: its script asks for
/// 127.0.0.1, or for a name of its own that leads there. Browser extensions and
/// desktop apps have an origin that is no page's.
fn from_the_web(req: &Request) -> bool {
    let host = |url: &str| reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string));
    let page = match req.header("origin").map(str::trim) {
        None | Some("") => req.header("sec-fetch-site").is_some_and(|s| s.eq_ignore_ascii_case("cross-site")),
        Some(o) if o.starts_with("http://") || o.starts_with("https://") => !host(o).is_some_and(|h| at_home(&h)),
        Some(o) => o == "null",
    };
    let asked = req.header("host").and_then(|h| host(&format!("http://{h}/")));
    page || asked.is_some_and(|h| !at_home(&h) && h.trim_matches(['[', ']']).parse::<IpAddr>().is_err())
}

pub(crate) fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bearer(req: &Request) -> Option<String> {
    let h = req.header("authorization")?.trim();
    let (scheme, token) = h.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string())
}

impl Api {
    /// The Gemini Web client for the current provider settings.
    pub async fn client(&self) -> Result<gw::Client, crate::providers::ProviderError> {
        let rt = crate::config::gemini_web_runtime(&*self.state.config.read().await);
        let key = format!("{}|{:?}|{}|{:?}", rt.api_key, rt.account, rt.api_base, rt.proxy);
        let mut slot = self.client.lock().await;
        if let Some((k, c)) = slot.as_ref() {
            if *k == key {
                return Ok(c.clone());
            }
        }
        let c = gw::Client::new(&self.state.http, &rt)?;
        *slot = Some((key, c.clone()));
        Ok(c)
    }

    fn authorized(&self, req: &Request) -> bool {
        let want = self.settings.api_key.as_str();
        if want.is_empty() {
            return true;
        }
        let given = bearer(req)
            .or_else(|| req.header("x-api-key").map(str::to_string))
            .or_else(|| req.header("x-goog-api-key").map(str::to_string))
            .or_else(|| req.query_param("key"))
            .unwrap_or_default();
        constant_eq(given.trim(), want)
    }

    /// `Err(retry_after_secs)` when the client is over its limit.
    fn rate_limited(&self, peer: &str) -> Result<(), u64> {
        let max = self.settings.rate_limit;
        if max == 0 {
            return Ok(());
        }
        let mut map = self.limiter.lock().unwrap();
        let now = Instant::now();
        map.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
        let entry = map.entry(peer.to_string()).or_insert((now, 0));
        entry.1 += 1;
        if entry.1 > max {
            return Err(60u64.saturating_sub(now.duration_since(entry.0).as_secs()).max(1));
        }
        Ok(())
    }

    async fn handle(self: Arc<Self>, req: Request) -> Reply {
        let path = req.path.trim_end_matches('/').to_string();
        let path = if path.is_empty() { "/".to_string() } else { path };
        if path == "/health" {
            return Reply::json(200, &json!({ "status": "ok", "service": "punibot-gemini-web-api" }));
        }
        if let Err(wait) = self.rate_limited(&req.peer) {
            return Reply::text(429, "Too Many Requests").with_header("Retry-After", &wait.to_string());
        }
        if path == "/admin/cookies" {
            return self.admin(&req).await;
        }
        // Route: protocol and the path under its version prefix.
        let anthropic = req.header("anthropic-version").is_some();
        let (proto, rest) = if let Some(r) = path.strip_prefix("/openai/v1") {
            (Proto::OpenAi, r)
        } else if let Some(r) = path.strip_prefix("/claude/v1") {
            (Proto::Claude, r)
        } else if let Some(r) = path.strip_prefix("/gemini/v1beta").or_else(|| path.strip_prefix("/v1beta")) {
            (Proto::Gemini, r)
        } else if let Some(r) = path.strip_prefix("/v1") {
            if r.starts_with("/messages") || (anthropic && r.starts_with("/models")) {
                (Proto::Claude, r)
            } else {
                (Proto::OpenAi, r)
            }
        } else if path == "/" {
            return self.index(&req);
        } else {
            return Reply::json(404, &json!({ "status": 404, "error": "Not Found", "message": format!("Cannot {} {}", req.method, req.path) }));
        };
        if self.settings.api_key.is_empty() && from_the_web(&req) {
            return error(proto, 403, if proto == Proto::Claude { "permission_error" } else { "forbidden" }, "This server has no API key, so web pages may not use it. Set one in PUNI (Settings → API server) and send it along.");
        }
        if !self.authorized(&req) {
            return error(proto, 401, if proto == Proto::Claude { "authentication_error" } else { "invalid_api_key" }, "missing or wrong API key");
        }
        let rest = rest.to_string();
        let reply = match proto {
            Proto::OpenAi => openai::route(&self, &req, &rest).await,
            Proto::Claude => claude::route(&self, &req, &rest).await,
            Proto::Gemini => gemini::route(&self, &req, &rest).await,
        };
        reply.unwrap_or_else(|| error(proto, 404, if proto == Proto::Claude { "not_found_error" } else { "not_found" }, &format!("Cannot {} {}", req.method, req.path)))
    }

    fn index(&self, req: &Request) -> Reply {
        let base = self.settings.address_for(req);
        Reply::json(
            200,
            &json!({
                "service": "punibot Gemini Web API",
                "openai": format!("{base}/v1 (or {base}/openai/v1)"),
                "claude": format!("{base}/v1/messages (or {base}/claude/v1)"),
                "gemini": format!("{base}/v1beta (or {base}/gemini/v1beta)"),
                "routes": [
                    "GET /v1/models", "POST /v1/chat/completions", "POST /v1/images/generations", "POST /v1/audio/speech",
                    "POST|GET /v1/videos", "GET|DELETE /v1/videos/{id}", "GET /v1/videos/{id}/content",
                    "POST /v1/messages", "POST /v1/messages/count_tokens",
                    "GET /v1beta/models", "POST /v1beta/models/{model}:generateContent", "POST /v1beta/models/{model}:streamGenerateContent",
                    "POST /v1beta/models/{model}:predictLongRunning", "GET /v1beta/models/{model}/operations/{id}", "GET /v1beta/files/{id}:download",
                    "POST /gemini/v1beta/deepresearch", "POST /gemini/v1beta/deepresearch/stream", "POST /gemini/v1beta/interactions", "GET /gemini/v1beta/interactions/{id}",
                    "GET|POST /admin/cookies", "GET /health"
                ],
                "models": "suffix a model with -canvas for canvas documents or -music for music"
            }),
        )
    }

    /// `/admin/cookies`: push a fresh Cookie header (saved as the provider's key) or read the session.
    async fn admin(&self, req: &Request) -> Reply {
        let key = self.settings.admin_key.as_str();
        if key.is_empty() {
            return Reply::json(404, &json!({ "status": 404, "error": "Not Found", "message": format!("Cannot {} {}", req.method, req.path) }));
        }
        if !bearer(req).is_some_and(|t| constant_eq(&t, key)) {
            return Reply::json(401, &json!({ "error": "unauthorized" }));
        }
        let rt = crate::config::gemini_web_runtime(&*self.state.config.read().await);
        match req.method.as_str() {
            "GET" => match gw::cookie_status(&rt).await {
                None => Reply::json(503, &json!({ "error": "no active Gemini session" })),
                Some((fp, age, info)) => Reply::json(
                    200,
                    &json!({
                        "psid_fingerprint": fp,
                        "cache_age_seconds": age,
                        "updated_at": info.updated_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default(),
                        "source": info.source,
                    }),
                ),
            },
            "POST" => {
                let body = match req.json() {
                    Ok(v) => v,
                    Err(_) => return Reply::json(400, &json!({ "error": "invalid JSON body: expected {\"cookies\": \"<Cookie header>\"}" })),
                };
                let Some(header) = body.get("cookies").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()).map(str::to_string) else {
                    return Reply::json(400, &json!({ "error": "cookies is required" }));
                };
                match gw::push_cookies(&self.state.http, &rt, &header).await {
                    Ok(changed) => {
                        if changed {
                            // Keep it: the provider's key is the configured cookie.
                            let mut cfg = self.state.config.write().await;
                            cfg.providers.entry("gemini_web".into()).or_default().api_key = Some(header.clone());
                            let _ = crate::config::save_config(&cfg);
                        }
                        let info = gw::cookie_status(&crate::config::gemini_web_runtime(&*self.state.config.read().await)).await.map(|s| s.2).unwrap_or_default();
                        Reply::json(
                            200,
                            &json!({
                                "status": if changed { "updated" } else { "noop" },
                                "source": if info.source.is_empty() { "config".to_string() } else { info.source },
                                "updated_at": info.updated_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default(),
                            }),
                        )
                    }
                    Err(e) if e.bad => Reply::json(400, &json!({ "error": e.message })),
                    Err(e) => Reply::json(502, &json!({ "error": e.message })),
                }
            }
            _ => Reply::json(405, &json!({ "error": "method not allowed" })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_can_be_opened() {
        for (host, url) in [
            ("127.0.0.1", "http://127.0.0.1:4981"),
            ("localhost", "http://localhost:4981"),
            ("192.168.1.7", "http://192.168.1.7:4981"),
            ("0.0.0.0", "http://127.0.0.1:4981"),
            ("::1", "http://[::1]:4981"),
            ("[::1]", "http://[::1]:4981"),
            ("::", "http://[::1]:4981"),
            ("fd00::7", "http://[fd00::7]:4981"),
        ] {
            let made = Settings { host: host.into(), ..Settings::default() }.base_url();
            assert_eq!(made, url);
            assert!(reqwest::Url::parse(&made).is_ok(), "{made}");
        }
        assert_eq!(address(" ::1 ", "80"), "http://[::1]:80");
        for good in ["192.168.1.7:4981", "my-pc", "my_pc.local:80", "[fe80::1]:4981", "[::1]"] {
            assert!(plain_host(good), "{good}");
        }
        for bad in ["", ":80", "a/b", "a@b", "a b", "a:", "a:x", "a:+80", "a:99999", "a:80/x", "[::1", "[x]:80", "[::1]x", "a\"b", "::1"] {
            assert!(!plain_host(bad), "{bad}");
        }
    }

    #[test]
    fn only_pages_of_the_web_are_foreign() {
        let from = |headers: &[(&str, &str)]| from_the_web(&Request { headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() });
        let host = ("host", "127.0.0.1:4981");
        for origin in ["https://evil.example", "http://evil.example:4981", "null", "http://8.8.8.8", "https://127.0.0.1.evil.example"] {
            assert!(from(&[host, ("origin", origin)]), "{origin}");
        }
        for origin in ["http://localhost:3000", "http://127.0.0.1:8080", "http://[::1]:5173", "http://192.168.1.7:3000", "chrome-extension://abcdef", "app://obsidian.md", "file://"] {
            assert!(!from(&[host, ("origin", origin)]), "{origin}");
        }
        assert!(from(&[host, ("sec-fetch-site", "cross-site")]));
        // A name of the page's own that leads to this PC.
        assert!(from(&[("host", "evil.example:4981")]));
        for h in ["127.0.0.1:4981", "localhost:4981", "[::1]:4981", "192.168.1.7:4981", "my-pc:4981", "host.docker.internal:4981"] {
            assert!(!from(&[("host", h)]), "{h}");
        }
        assert!(!from(&[]));
    }
}
