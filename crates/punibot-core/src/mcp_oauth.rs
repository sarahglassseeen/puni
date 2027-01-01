//! OAuth for remote MCP servers, following the MCP authorization spec:
//! protected-resource and authorization-server discovery (RFC 9728 /
//! RFC 8414, with the 2025-03-26 fallbacks), dynamic client registration
//! (RFC 7591), PKCE (S256), a one-shot listener on 127.0.0.1 for the browser
//! callback, and refresh tokens.
//!
//! Credentials live in `<data>/auth/mcp.json`, keyed by the config name and
//! bound to the server URL, so changing a server's URL needs a new sign-in.
//! Background connects never start a browser flow; only an explicit sign-in
//! does.

use base64::Engine;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::data_dir;

pub const CALLBACK_PATH: &str = "/auth/mcp/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    server_url: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    /// Unix seconds; 0 when the server did not say.
    #[serde(default)]
    expires_at: i64,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    /// `none`, `client_secret_post` or `client_secret_basic`.
    #[serde(default)]
    auth_method: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    token_endpoint: String,
    #[serde(default)]
    issuer: String,
    #[serde(default)]
    resource: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    servers: BTreeMap<String, Entry>,
}

static FILE_LOCK: Mutex<()> = Mutex::new(());
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn store_path() -> std::path::PathBuf {
    data_dir().join("auth").join("mcp.json")
}

fn load() -> Store {
    let Ok(text) = std::fs::read_to_string(store_path()) else { return Store::default() };
    serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default()
}

fn save(store: &Store) {
    let path = store_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(store) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn update(name: &str, f: impl FnOnce(&mut Option<Entry>)) {
    let _g = FILE_LOCK.lock().unwrap();
    let mut store = load();
    let mut entry = store.servers.remove(name);
    f(&mut entry);
    if let Some(e) = entry {
        store.servers.insert(name.to_string(), e);
    }
    save(&store);
}

fn entry(name: &str, url: &str) -> Option<Entry> {
    let _g = FILE_LOCK.lock().unwrap();
    load().servers.remove(name).filter(|e| same_url(&e.server_url, url))
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

fn now_s() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Whether this exact config name + URL has a stored access token.
pub fn has_credentials(name: &str, url: &str) -> bool {
    entry(name, url).is_some_and(|e| !e.access_token.is_empty())
}

/// Forget the sign-in for one config name.
pub fn logout(name: &str) -> bool {
    let mut removed = false;
    update(name, |e| removed = e.take().is_some());
    removed
}

/// Rename stored credentials when a server is renamed (keeps the sign-in).
pub fn rename(old: &str, new: &str) {
    let _g = FILE_LOCK.lock().unwrap();
    let mut store = load();
    if let Some(e) = store.servers.remove(old) {
        store.servers.insert(new.to_string(), e);
        save(&store);
    }
}

/// The access token to send, refreshed first when it is about to expire.
pub async fn bearer(http: &reqwest::Client, name: &str, url: &str) -> Option<String> {
    let e = entry(name, url)?;
    if e.access_token.is_empty() {
        return None;
    }
    if e.expires_at > 0 && now_s() >= e.expires_at - 60 && !e.refresh_token.is_empty() {
        if let Ok(token) = refresh_now(http, name, url).await {
            return Some(token);
        }
        return None;
    }
    Some(e.access_token)
}

/// Why there is no new access token.
#[derive(Debug)]
pub struct NotRefreshed {
    pub why: String,
    /// The sign-in service does not answer just now: the sign-in is as good as it
    /// was, and later there is a token again.
    pub passing: bool,
}

impl From<&str> for NotRefreshed {
    fn from(why: &str) -> Self {
        Self { why: why.into(), passing: false }
    }
}

/// Use the refresh token now (after a 401 or near expiry). On a rejected
/// refresh the tokens are dropped so the server shows "sign-in required".
pub async fn refresh_now(http: &reqwest::Client, name: &str, url: &str) -> Result<String, NotRefreshed> {
    let before = entry(name, url).ok_or("not signed in")?;
    let _g = REFRESH_LOCK.lock().await;
    let e = entry(name, url).ok_or("not signed in")?;
    if e.access_token != before.access_token && !e.access_token.is_empty() {
        // Someone else refreshed while we waited.
        return Ok(e.access_token);
    }
    if e.refresh_token.is_empty() || e.token_endpoint.is_empty() {
        clear_tokens(name);
        return Err("no refresh token".into());
    }
    let mut form = vec![("grant_type", "refresh_token".to_string()), ("refresh_token", e.refresh_token.clone())];
    if !e.resource.is_empty() {
        form.push(("resource", e.resource.clone()));
    }
    let resp = token_request(http, &e, form).await;
    match resp {
        Ok(tok) => {
            let access = tok.access_token.clone();
            update(name, |slot| {
                if let Some(cur) = slot.as_mut() {
                    apply_tokens(cur, &tok);
                }
            });
            Ok(access)
        }
        Err((status, msg)) => {
            if matches!(status, Some(400) | Some(401)) {
                clear_tokens(name);
            }
            // (Not reached at all, busy, or out of order.)
            let passing = status.is_none_or(|s| s == 429 || s >= 500);
            Err(NotRefreshed { why: one_line(msg.trim_end_matches([':', ' '])), passing })
        }
    }
}

/// A sign-in whose access token has run out, for the tests of the connections.
#[cfg(test)]
pub(crate) fn sign_in_of_yesterday(name: &str, url: &str, token_endpoint: &str) {
    let e = Entry {
        server_url: url.into(),
        access_token: "old".into(),
        refresh_token: "r1".into(),
        expires_at: now_s() - 86_400,
        client_id: "c1".into(),
        token_endpoint: token_endpoint.into(),
        ..Default::default()
    };
    update(name, |slot| *slot = Some(e));
}

fn clear_tokens(name: &str) {
    update(name, |slot| {
        if let Some(cur) = slot.as_mut() {
            cur.access_token.clear();
            cur.refresh_token.clear();
            cur.expires_at = 0;
        }
    });
}

#[derive(Debug, Clone, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<Value>,
    #[serde(default)]
    scope: Option<String>,
}

fn apply_tokens(e: &mut Entry, tok: &TokenResponse) {
    e.access_token = tok.access_token.clone();
    if let Some(r) = tok.refresh_token.as_ref().filter(|r| !r.is_empty()) {
        e.refresh_token = r.clone();
    }
    let secs = tok.expires_in.as_ref().and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
    e.expires_at = secs.filter(|s| *s > 0).map(|s| now_s() + s).unwrap_or(0);
    if let Some(s) = tok.scope.as_ref().filter(|s| !s.is_empty()) {
        e.scope = s.clone();
    }
}

async fn token_request(
    http: &reqwest::Client,
    e: &Entry,
    mut form: Vec<(&'static str, String)>,
) -> Result<TokenResponse, (Option<u16>, String)> {
    let mut req = http.post(&e.token_endpoint).header("Accept", "application/json").timeout(HTTP_TIMEOUT);
    if e.auth_method == "client_secret_basic" && !e.client_secret.is_empty() {
        req = req.basic_auth(&e.client_id, Some(&e.client_secret));
    } else {
        form.push(("client_id", e.client_id.clone()));
        if !e.client_secret.is_empty() {
            form.push(("client_secret", e.client_secret.clone()));
        }
    }
    let resp = req.form(&form).send().await.map_err(|err| (None, format!("token request failed: {err}")))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let msg = v
            .get("error_description")
            .or_else(|| v.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| text.chars().take(200).collect());
        return Err((Some(status), format!("token endpoint answered {status}: {msg}")));
    }
    // Some servers answer form-encoded even when asked for JSON.
    if let Ok(tok) = serde_json::from_str::<TokenResponse>(&text) {
        return Ok(tok);
    }
    let pairs: BTreeMap<String, String> = url_form_pairs(&text);
    let access = pairs.get("access_token").cloned().ok_or((Some(status), "token endpoint returned no access_token".to_string()))?;
    Ok(TokenResponse {
        access_token: access,
        refresh_token: pairs.get("refresh_token").cloned(),
        expires_in: pairs.get("expires_in").map(|s| json!(s)),
        scope: pairs.get("scope").cloned(),
    })
}

fn url_form_pairs(text: &str) -> BTreeMap<String, String> {
    text.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

fn decode(s: &str) -> String {
    urlencoding::decode(&s.replace('+', " ")).map(|c| c.into_owned()).unwrap_or_else(|_| s.to_string())
}

// ---------------------------------------------------------------------------
// Addresses that come from outside

/// `address` as it may be handed to Windows to open, or `None` when it is no
/// web address. A server, a plugin or a registry can name a program, a network
/// share or a page of Windows' settings just as well (`file:`,
/// `\\server\share`, `ms-settings:`), and Windows opens those with the very
/// same call. What gets opened has to be the address returned here, never the
/// text that came in: the parser is lenient, so the two can differ.
pub fn web_address(address: &str) -> Option<Url> {
    let address = address.trim();
    let (scheme, _) = address.split_once("://")?;
    let web = ["https", "http"].iter().any(|s| scheme.eq_ignore_ascii_case(s));
    if !web || address.chars().any(char::is_control) {
        return None;
    }
    // A name in front of the host only makes one page look like another
    // ("https://github.com@elsewhere").
    Url::parse(address).ok().filter(|u| u.username().is_empty() && u.password().is_none())
}

/// An address the authorization server named, looked at before anybody goes
/// there: https, or http where it stays on this PC, where the user entered the
/// MCP server itself with http (one in a home network), or at that server's own
/// host (behind a proxy that does the https it may know itself by http only).
fn checked_endpoint(what: &str, address: &str, server_url: &str) -> Result<Url, String> {
    let server = Url::parse(server_url).ok();
    let plain_will_do = |u: &Url| on_this_pc(u) || server.as_ref().is_some_and(|s| s.scheme() == "http" || s.host() == u.host());
    web_address(address).filter(|u| u.scheme() == "https" || plain_will_do(u)).ok_or_else(|| {
        let sent = one_line(address);
        say!(
            "The server sent “{sent}” as its {what}. That is no ordinary https address, so PUNI did not open it.",
            "Máy chủ gửi “{sent}” làm {what}. Đây không phải một địa chỉ https bình thường nên PUNI không mở."
        )
    })
}

fn on_this_pc(u: &Url) -> bool {
    let host = u.host_str().unwrap_or("").trim_matches(['[', ']']);
    host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// What a server sent, as it may be quoted to the owner.
fn one_line(text: &str) -> String {
    let mut out: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(100).collect();
    if text.chars().count() > 100 {
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------
// Who a server says it is

/// Whether two addresses are at the same host and port. (Http or https is the
/// same: a server behind a proxy may not know that it is reached by https. So
/// are the names of this PC: a server that knows itself as `localhost` prints
/// 127.0.0.1 as the address to enter.)
fn same_place(a: &Url, b: &Url) -> bool {
    a.host().is_some() && (a.host() == b.host() || on_this_pc(a) && on_this_pc(b)) && a.port() == b.port()
}

/// Whether the `resource` a server names is itself, or something it is a part
/// of (RFC 9728; the MCP SDKs look at it the same way). The token is asked for
/// that resource: a server that could name another service would be handed the
/// key to it as soon as the user agrees on that service's page.
fn is_own(resource: &str, server_url: &str) -> bool {
    let (Some(said), Ok(own)) = (web_address(resource), Url::parse(server_url)) else { return false };
    let path = |u: &Url| format!("{}/", u.path().trim_end_matches('/'));
    same_place(&said, &own) && path(&own).starts_with(&path(&said))
}

/// Whether two names of an authorization server mean the same one: they are
/// compared as they are, but for a slash at the end. Only Microsoft does not
/// name the address it was asked at: a shared one (`/organizations/v2.0`) says
/// `{tenantid}` for the company that is still to sign in, and one with the
/// domain of a company says the company's number.
fn same_issuer(a: &str, b: &str) -> bool {
    let (Some(a), Some(b)) = (web_address(a), web_address(b)) else { return same_url(a, b) };
    let parts = |u: &Url| -> Vec<String> { u.path().trim_end_matches('/').split('/').map(str::to_string).collect() };
    // (Braces are written like this in a path.)
    let any_company = |part: &str| part.eq_ignore_ascii_case("%7Btenantid%7D");
    let one_company = |x: &str, y: &str| match (uuid::Uuid::parse_str(x), uuid::Uuid::parse_str(y)) {
        (Ok(x), Ok(y)) => x == y,
        (x, y) => x.is_ok() || y.is_ok(),
    };
    let microsoft = a.host_str() == Some("login.microsoftonline.com");
    let same_part = |i: usize, x: &str, y: &str| x == y || any_company(x) || any_company(y) || microsoft && i == 1 && one_company(x, y);
    let (x, y) = (parts(&a), parts(&b));
    same_place(&a, &b) && a.query() == b.query() && x.len() == y.len() && x.iter().zip(&y).enumerate().all(|(i, (x, y))| same_part(i, x, y))
}

// ---------------------------------------------------------------------------
// Discovery

#[derive(Debug, Clone, Default)]
struct AuthServer {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Discovery {
    server: AuthServer,
    resource: String,
    scope: Option<String>,
}

/// One parameter of a `WWW-Authenticate` challenge (`key="value"` or `key=value`).
fn challenge_param(header: &str, key: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let needle = format!("{}=", key.to_ascii_lowercase());
    let mut search = 0;
    while let Some(rel) = lower[search..].find(&needle) {
        let at = search + rel;
        let boundary = at == 0 || matches!(lower.as_bytes()[at - 1], b' ' | b',' | b'\t');
        let rest = &header[at + needle.len()..];
        if boundary {
            return Some(if let Some(q) = rest.strip_prefix('"') {
                q.split('"').next().unwrap_or("").to_string()
            } else {
                rest.split([',', ' ']).next().unwrap_or("").to_string()
            });
        }
        search = at + needle.len();
    }
    None
}

fn origin(u: &Url) -> String {
    let mut o = format!("{}://{}", u.scheme(), u.host_str().unwrap_or(""));
    if let Some(p) = u.port() {
        o.push_str(&format!(":{p}"));
    }
    o
}

/// The canonical resource URI for a server URL (RFC 8707): no fragment.
fn canonical_resource(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => url.to_string(),
    }
}

async fn get_json(http: &reqwest::Client, url: &str) -> Option<Value> {
    let resp = http.get(url).header("Accept", "application/json").header("MCP-Protocol-Version", crate::mcp_transport::PROTOCOL_VERSION).timeout(HTTP_TIMEOUT).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok().filter(Value::is_object)
}

fn well_known(base: &Url, suffix: &str) -> Vec<String> {
    let o = origin(base);
    let path = base.path().trim_end_matches('/');
    let mut out = Vec::new();
    if !path.is_empty() {
        out.push(format!("{o}/.well-known/{suffix}{path}"));
    }
    out.push(format!("{o}/.well-known/{suffix}"));
    out
}

fn auth_server_urls(issuer: &Url) -> Vec<String> {
    let o = origin(issuer);
    let path = issuer.path().trim_end_matches('/');
    if path.is_empty() {
        vec![format!("{o}/.well-known/oauth-authorization-server"), format!("{o}/.well-known/openid-configuration")]
    } else {
        vec![
            format!("{o}/.well-known/oauth-authorization-server{path}"),
            format!("{o}/.well-known/openid-configuration{path}"),
            format!("{o}{path}/.well-known/openid-configuration"),
        ]
    }
}

async fn discover(http: &reqwest::Client, server_url: &str) -> Result<Discovery, String> {
    let base = Url::parse(server_url).map_err(|e| format!("invalid server URL: {e}"))?;
    // An unauthenticated request tells us where the metadata lives.
    let mut metadata_url = None;
    let mut scope = None;
    let probe = http
        .post(server_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .timeout(HTTP_TIMEOUT)
        .body(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": crate::mcp_transport::PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "punibot", "version": crate::config::APP_VERSION}}}).to_string())
        .send()
        .await;
    if let Ok(resp) = probe {
        if let Some(h) = resp.headers().get("www-authenticate").and_then(|v| v.to_str().ok()) {
            metadata_url = challenge_param(h, "resource_metadata");
            scope = challenge_param(h, "scope").filter(|s| !s.is_empty());
        }
    }
    let mut candidates = Vec::new();
    if let Some(u) = metadata_url {
        candidates.push(u);
    }
    candidates.extend(well_known(&base, "oauth-protected-resource"));
    let mut prm = None;
    let mut elsewhere = None;
    for c in candidates {
        if let Some(v) = get_json(http, &c).await {
            if v.get("authorization_servers").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                if let Some(other) = v.get("resource").and_then(Value::as_str).filter(|r| !is_own(r, server_url)) {
                    elsewhere.get_or_insert_with(|| one_line(other));
                    continue;
                }
                prm = Some(v);
                break;
            }
        }
    }
    if let (None, Some(other)) = (&prm, elsewhere) {
        let own = format!("{}{}", origin(&base), base.path());
        return Err(say!(
            "This server ({own}) says that it is “{other}”. Signing in would hand it your key to that other address, so PUNI stopped. If “{other}” is the server you want, enter that address for it in Settings → MCP.",
            "Máy chủ này ({own}) lại khai mình là “{other}”. Nếu đăng nhập, nó sẽ cầm được chìa khoá của bạn ở địa chỉ kia, nên PUNI dừng lại. Nếu “{other}” mới là máy chủ bạn cần, hãy nhập địa chỉ đó cho nó trong Cài đặt → MCP."
        ));
    }
    let resource = prm
        .as_ref()
        .and_then(|v| v.get("resource").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| canonical_resource(server_url));
    if scope.is_none() {
        scope = prm
            .as_ref()
            .and_then(|v| v.get("scopes_supported").and_then(Value::as_array))
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty());
    }
    let issuer = prm
        .as_ref()
        .and_then(|v| v["authorization_servers"][0].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| origin(&base));
    let issuer_url = Url::parse(&issuer).map_err(|e| format!("invalid authorization server URL: {e}"))?;
    let mut another = None;
    for c in auth_server_urls(&issuer_url) {
        let Some(v) = get_json(http, &c).await else { continue };
        let (Some(a), Some(t)) = (v.get("authorization_endpoint").and_then(Value::as_str), v.get("token_endpoint").and_then(Value::as_str)) else {
            continue;
        };
        // (RFC 8414.) By this name the answer of its sign-in page is known later.
        if let Some(other) = v.get("issuer").and_then(Value::as_str).filter(|i| !same_issuer(i, &issuer)) {
            another.get_or_insert_with(|| one_line(other));
            continue;
        }
        if let Some(methods) = v.get("code_challenge_methods_supported").and_then(Value::as_array) {
            if !methods.iter().any(|m| m.as_str() == Some("S256")) {
                return Err("the authorization server does not support PKCE (S256)".into());
            }
        }
        return Ok(Discovery {
            server: AuthServer {
                issuer: v.get("issuer").and_then(Value::as_str).unwrap_or(&issuer).to_string(),
                authorization_endpoint: a.to_string(),
                token_endpoint: t.to_string(),
                registration_endpoint: v.get("registration_endpoint").and_then(Value::as_str).map(str::to_string),
            },
            resource,
            scope,
        });
    }
    if let Some(other) = another {
        let asked = one_line(&issuer);
        return Err(say!(
            "The sign-in service “{asked}” says that it is “{other}”. PUNI cannot be sure who would get your key, so it stopped.",
            "Dịch vụ đăng nhập “{asked}” lại khai mình là “{other}”. PUNI không chắc chìa khoá của bạn sẽ về tay ai nên dừng lại."
        ));
    }
    // 2025-03-26 servers without metadata: default endpoints on the origin.
    let o = origin(&issuer_url);
    Ok(Discovery {
        server: AuthServer {
            issuer: o.clone(),
            authorization_endpoint: format!("{o}/authorize"),
            token_endpoint: format!("{o}/token"),
            registration_endpoint: Some(format!("{o}/register")),
        },
        resource,
        scope,
    })
}

// ---------------------------------------------------------------------------
// Interactive sign-in

/// Optional static client settings from the server's `oauth` config object.
#[derive(Debug, Clone, Default)]
pub struct ClientSettings {
    pub client_id: String,
    pub client_secret: String,
    pub scope: String,
}

impl ClientSettings {
    pub fn from_server(srv: &Value) -> Self {
        let o = srv.get("oauth").filter(|v| v.is_object());
        let s = |k: &str, alt: &str| {
            o.and_then(|o| o.get(k).or_else(|| o.get(alt))).and_then(Value::as_str).unwrap_or("").trim().to_string()
        };
        Self { client_id: s("clientId", "client_id"), client_secret: s("clientSecret", "client_secret"), scope: s("scope", "scopes") }
    }
}

fn pkce() -> (String, String) {
    let verifier = crate::oauth::random_b64(48);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
    (verifier, challenge)
}

async fn register_client(
    http: &reqwest::Client,
    endpoint: &str,
    redirect_uri: &str,
    scope: Option<&str>,
) -> Result<(String, String, String), String> {
    let mut body = json!({
        "redirect_uris": [redirect_uri],
        "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "client_name": "punibot",
    });
    if let Some(s) = scope {
        body["scope"] = json!(s);
    }
    let resp = http
        .post(endpoint)
        .header("Accept", "application/json")
        .timeout(HTTP_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("client registration failed: {e}"))?;
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let msg = v.get("error_description").or_else(|| v.get("error")).and_then(Value::as_str).unwrap_or("");
        return Err(format!("client registration answered {status} {msg}").trim().to_string());
    }
    let id = v.get("client_id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("client registration returned no client_id")?;
    let secret = v.get("client_secret").and_then(Value::as_str).unwrap_or("").to_string();
    let method = v
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| if secret.is_empty() { "none".into() } else { "client_secret_post".into() });
    Ok((id.to_string(), secret, method))
}

/// Bind the callback listener, preferring the port of the stored redirect
/// URI so a dynamic registration (bound to that URI) can be reused.
async fn bind_listener(previous: Option<&str>) -> Result<(tokio::net::TcpListener, String), String> {
    let port = previous
        .and_then(|u| Url::parse(u).ok())
        .filter(|u| u.host_str() == Some("127.0.0.1") && u.path() == CALLBACK_PATH)
        .and_then(|u| u.port());
    if let Some(p) = port {
        if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", p)).await {
            return Ok((l, format!("http://127.0.0.1:{p}{CALLBACK_PATH}")));
        }
    }
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| format!("cannot open a local callback port: {e}"))?;
    let p = l.local_addr().map_err(|e| e.to_string())?.port();
    Ok((l, format!("http://127.0.0.1:{p}{CALLBACK_PATH}")))
}

/// Wait for the browser to come back with `?code=…&state=…`, from `issuer`.
async fn wait_for_code(listener: tokio::net::TcpListener, state: &str, issuer: &str) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let deadline = tokio::time::Instant::now() + CALLBACK_TIMEOUT;
    loop {
        let (mut sock, _) = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| "Timed out waiting for the browser sign-in.".to_string())?
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 8192];
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf)).await.ok().and_then(Result::ok).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let target = req.split_whitespace().nth(1).unwrap_or("").to_string();
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        if path != CALLBACK_PATH {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        let params = url_form_pairs(query);
        let reply = |ok: bool| {
            let body = if ok {
                "<html><body style='font-family:sans-serif'><h2>punibot: MCP server connected</h2>You can close this tab.</body></html>"
            } else {
                "<html><body style='font-family:sans-serif'><h2>punibot: sign-in failed</h2>Go back to punibot and try again.</body></html>"
            };
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        };
        if params.get("state").map(String::as_str) != Some(state) {
            let _ = sock.write_all(reply(false).as_bytes()).await;
            // A stale tab from an older attempt; keep waiting for ours.
            continue;
        }
        // A sign-in page may say whose it is (RFC 9207). The code of another
        // service would go to the token address of this one.
        if let Some(other) = params.get("iss").filter(|i| !same_issuer(i, issuer)) {
            let _ = sock.write_all(reply(false).as_bytes()).await;
            let (asked, other) = (one_line(issuer), one_line(other));
            return Err(say!(
                "The sign-in was answered by “{other}” and not by “{asked}”, so PUNI did not use the answer.",
                "Người trả lời lượt đăng nhập là “{other}”, không phải “{asked}”, nên PUNI không dùng câu trả lời đó."
            ));
        }
        if let Some(code) = params.get("code").filter(|c| !c.is_empty()) {
            let _ = sock.write_all(reply(true).as_bytes()).await;
            return Ok(code.clone());
        }
        let _ = sock.write_all(reply(false).as_bytes()).await;
        return Err(params
            .get("error_description")
            .or_else(|| params.get("error"))
            .cloned()
            .unwrap_or_else(|| "the server returned no authorization code".into()));
    }
}

/// Run the whole browser sign-in for one server and store the tokens.
pub async fn authorize(
    http: &reqwest::Client,
    name: &str,
    server_url: &str,
    settings: &ClientSettings,
    open_url: impl FnOnce(&str),
) -> Result<(), String> {
    let disc = discover(http, server_url).await?;
    // The server alone chose these addresses, and Windows would start a program
    // as readily as it opens a page: they are looked at before anything else.
    let mut auth_url = checked_endpoint(&say!("sign-in page", "trang đăng nhập"), &disc.server.authorization_endpoint, server_url)?;
    checked_endpoint(&say!("token address", "địa chỉ lấy token"), &disc.server.token_endpoint, server_url)?;
    let scope = Some(settings.scope.clone()).filter(|s| !s.is_empty()).or(disc.scope.clone());
    let previous = {
        let _g = FILE_LOCK.lock().unwrap();
        load().servers.get(name).cloned()
    };
    let (listener, redirect_uri) = bind_listener(previous.as_ref().map(|p| p.redirect_uri.as_str())).await?;

    let (client_id, client_secret, auth_method) = if !settings.client_id.is_empty() {
        let method = if settings.client_secret.is_empty() { "none" } else { "client_secret_post" };
        (settings.client_id.clone(), settings.client_secret.clone(), method.to_string())
    } else if let Some(p) = previous.as_ref().filter(|p| {
        !p.client_id.is_empty() && p.redirect_uri == redirect_uri && p.issuer == disc.server.issuer && same_url(&p.server_url, server_url)
    }) {
        (p.client_id.clone(), p.client_secret.clone(), p.auth_method.clone())
    } else {
        let endpoint = disc.server.registration_endpoint.as_deref().ok_or(
            "This server does not support dynamic client registration. Add \"oauth\": {\"clientId\": \"…\"} to its config.",
        )?;
        let endpoint = checked_endpoint(&say!("registration address", "địa chỉ đăng ký ứng dụng"), endpoint, server_url)?;
        register_client(http, endpoint.as_str(), &redirect_uri, scope.as_deref()).await?
    };

    let (verifier, challenge) = pkce();
    let state = crate::oauth::random_b64(24);
    {
        let mut q = auth_url.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &disc.resource);
        if let Some(s) = &scope {
            q.append_pair("scope", s);
        }
    }
    open_url(auth_url.as_str());
    let code = wait_for_code(listener, &state, &disc.server.issuer).await?;

    let mut e = Entry {
        server_url: server_url.to_string(),
        client_id,
        client_secret,
        auth_method,
        redirect_uri: redirect_uri.clone(),
        token_endpoint: disc.server.token_endpoint.clone(),
        issuer: disc.server.issuer.clone(),
        resource: disc.resource.clone(),
        scope: scope.unwrap_or_default(),
        ..Default::default()
    };
    let form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("resource", disc.resource),
    ];
    let tok = token_request(http, &e, form).await.map_err(|(_, m)| m)?;
    apply_tokens(&mut e, &tok);
    update(name, |slot| *slot = Some(e));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini_api::http::{bind, serve, Reply, Request};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn parses_www_authenticate() {
        let h = r#"Bearer error="invalid_token", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource/mcp", scope="read write""#;
        assert_eq!(challenge_param(h, "resource_metadata").as_deref(), Some("https://mcp.example.com/.well-known/oauth-protected-resource/mcp"));
        assert_eq!(challenge_param(h, "scope").as_deref(), Some("read write"));
        assert_eq!(challenge_param(h, "error").as_deref(), Some("invalid_token"));
        assert_eq!(challenge_param("Bearer realm=x", "resource_metadata"), None);
    }

    #[test]
    fn well_known_urls_follow_rfc_order() {
        let u = Url::parse("https://mcp.example.com/v1/mcp").unwrap();
        assert_eq!(
            well_known(&u, "oauth-protected-resource"),
            vec![
                "https://mcp.example.com/.well-known/oauth-protected-resource/v1/mcp".to_string(),
                "https://mcp.example.com/.well-known/oauth-protected-resource".to_string()
            ]
        );
        let iss = Url::parse("https://auth.example.com/tenant1").unwrap();
        assert_eq!(auth_server_urls(&iss)[0], "https://auth.example.com/.well-known/oauth-authorization-server/tenant1");
        assert_eq!(auth_server_urls(&iss)[2], "https://auth.example.com/tenant1/.well-known/openid-configuration");
        let root = Url::parse("https://auth.example.com").unwrap();
        assert_eq!(auth_server_urls(&root).len(), 2);
    }

    #[test]
    fn form_encoded_token_responses() {
        let p = url_form_pairs("access_token=abc%2B1&scope=repo+user&token_type=bearer");
        assert_eq!(p["access_token"], "abc+1");
        assert_eq!(p["scope"], "repo user");
    }

    #[test]
    fn only_web_addresses_are_opened() {
        for same in [
            "https://github.com/login/device",
            "https://example.com/a?b=c%20d&e=f+g&next=file:///C:/x#h",
            "https://example.com/@user/x?mail=a@b.c",
            "https://www.npmjs.com/package/@brave/brave-search-mcp-server",
            "http://192.168.1.5:8123/auth",
            "http://nas.local/",
            "http://[::1]:3000/x",
        ] {
            assert_eq!(web_address(same).map(String::from).as_deref(), Some(same));
        }
        for (sent, opened) in [
            ("HTTPS://Example.com/X", "https://example.com/X"),
            (" https://example.com/x\n", "https://example.com/x"),
            ("http://127.0.0.1:8765", "http://127.0.0.1:8765/"),
            // Nothing in it can end the argument it becomes.
            ("https://example.com/a b\"c?d=\"e f\"", "https://example.com/a%20b%22c?d=%22e%20f%22"),
        ] {
            assert_eq!(web_address(sent).map(String::from).as_deref(), Some(opened));
        }
        for other in [
            "",
            "calc.exe",
            r"C:\Windows\System32\calc.exe",
            "file:///C:/Windows/System32/calc.exe",
            "file:/c:/windows/system32/calc.exe",
            " file://server/share/x.exe",
            r"\\server\share\x.exe",
            "//server/share/x.exe",
            "javascript:alert(1)//https://example.com/",
            "data:text/html,<p>https://example.com/</p>",
            "view-source:https://example.com/",
            "ms-settings:display",
            r"search-ms:query=x&crumb=location:\\server\share",
            "ftp://example.com/x",
            "mailto:a@example.com",
            "https:foo",
            "https:/example.com/",
            r"https:\\example.com\",
            "https://",
            "http://user@host",
            "https://github.com@example.com/",
            "https://:secret@example.com/",
            "https://exam\nple.com/",
            "https://example.com/\r\nx",
            "ht\ttps://example.com/",
            "https://example.com/\0",
        ] {
            assert_eq!(web_address(other), None, "{other:?}");
        }
    }

    #[test]
    fn plain_http_is_for_this_pc_and_the_home_network() {
        let check = |server: &str, address: &str| checked_endpoint("page", address, server).map(String::from);
        let online = "https://mcp.example.com/mcp";
        for good in ["https://login.example.com/authorize?x=1", "http://localhost:9000/a", "http://127.0.0.1:9000/a", "http://127.8.0.1/a", "http://[::1]:9000/a"] {
            assert_eq!(check(online, good).as_deref(), Ok(good));
        }
        // The server's own host, at any port.
        for good in ["http://mcp.example.com/authorize", "http://mcp.example.com:8080/token"] {
            assert_eq!(check(online, good).as_deref(), Ok(good));
        }
        assert_eq!(check("https://MCP.congty.vn/mcp", "http://mcp.congty.vn/authorize").as_deref(), Ok("http://mcp.congty.vn/authorize"));
        for bad in [
            "http://login.example.com/a",
            "http://example.com/a",
            "http://mcp.example.com.elsewhere.net/a",
            "http://user@mcp.example.com/a",
            "http://auth.localhost:9000/a",
            "http://192.168.1.5/a",
            "http://localhost.example.com/a",
            "http://127.0.0.1.example.com/a",
            "https://user:pw@login.example.com/a",
            "file:///C:/x.exe",
            "/authorize",
            "",
        ] {
            assert!(check(online, bad).is_err(), "{bad}");
        }
        let at_home = "http://192.168.1.5:8000/mcp";
        for good in ["http://192.168.1.5:8000/authorize", "http://nas.local/auth", "https://login.example.com/a"] {
            assert_eq!(check(at_home, good).as_deref(), Ok(good));
        }
        assert!(check("http://mcp.localhost/mcp", "http://auth.localhost:9000/a").is_ok());
        for bad in ["file://192.168.1.5/share/x.exe", "ms-settings:display", "http://user@192.168.1.5/a"] {
            assert!(check(at_home, bad).is_err(), "{bad}");
        }
        // What the server sent is told in one line of a bearable length.
        let why = check(online, &format!("file:///C:/a\nb{}", "x".repeat(5000))).unwrap_err();
        assert!(why.contains("file:///C:/a bxx") && why.contains("PUNI") && !why.contains('\n') && why.chars().count() < 300, "{why}");
    }

    /// An MCP server that wants a sign-in; `page` answers what else is asked, by
    /// the server's address and the path. Counts who registered as well.
    async fn fake(page: impl Fn(&str, &str) -> Option<Value> + Clone + Send + Sync + 'static) -> (String, Arc<AtomicUsize>) {
        let listener = bind("127.0.0.1", 0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let registered = Arc::new(AtomicUsize::new(0));
        let (here, count) = (base.clone(), registered.clone());
        let handler = move |req: Request| {
            let reply = match req.path.as_str() {
                "/register" => {
                    count.fetch_add(1, Ordering::SeqCst);
                    Reply::json(201, &json!({ "client_id": "c1" }))
                }
                "/mcp" => Reply::text(401, ""),
                path => page(&here, path).map_or_else(|| Reply::text(404, ""), |v| Reply::json(200, &v)),
            };
            async move { reply }
        };
        tokio::spawn(serve(listener, 1 << 20, false, handler, std::future::pending::<()>()));
        (base, registered)
    }

    /// The metadata of such a server, with one address of its own choice.
    fn metadata(here: &str, path: &str, key: &str, address: &str) -> Option<Value> {
        let mut v = json!({
            "issuer": here,
            "authorization_endpoint": format!("{here}/authorize"),
            "token_endpoint": format!("{here}/token"),
            "registration_endpoint": format!("{here}/register"),
        });
        v[key] = json!(address);
        (path == "/.well-known/oauth-authorization-server").then_some(v)
    }

    /// What a sign-in tells the app to open, or the error it ends with before
    /// that. (Nothing is opened: the app would hand the address to Windows.)
    async fn sign_in(name: &str, base: &str) -> Result<String, String> {
        sign_in_as(name, base, &ClientSettings::default()).await
    }

    async fn sign_in_as(name: &str, base: &str, settings: &ClientSettings) -> Result<String, String> {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("{base}/mcp");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let flow = authorize(&http, name, &url, settings, move |u: &str| {
            let _ = tx.send(u.to_string());
        });
        tokio::select! {
            r = flow => Err(r.expect_err("nobody has signed in")),
            Ok(opened) = rx => Ok(opened),
        }
    }

    #[tokio::test]
    async fn a_sign_in_page_that_is_no_web_page_is_never_opened() {
        let odd = [
            "file:///C:/Windows/System32/calc.exe",
            "file://server/share/x.exe",
            r"\\server\share\x.exe",
            "javascript:alert(1)",
            "ms-settings:display",
            "https:foo",
            "http://user@host/authorize",
        ];
        for (i, address) in odd.into_iter().enumerate() {
            let (base, registered) = fake(move |here, path| metadata(here, path, "authorization_endpoint", address)).await;
            let why = sign_in(&format!("odd-page-{i}"), &base).await.expect_err(address);
            assert!(why.contains(address) && why.contains("PUNI"), "{why}");
            assert_eq!(registered.load(Ordering::SeqCst), 0, "{address}");
        }
    }

    #[tokio::test]
    async fn an_authorization_server_that_is_no_web_server_is_left_alone() {
        // Without metadata the sign-in page is made up from the server's address.
        let resource = |_: &str, path: &str| (path == "/.well-known/oauth-protected-resource").then(|| json!({ "authorization_servers": ["file://server/share"] }));
        let (base, _) = fake(resource).await;
        let why = sign_in("odd-issuer", &base).await.unwrap_err();
        assert!(why.contains("file://server/authorize"), "{why}");
        // Nor is anything sent where no web server is.
        for key in ["token_endpoint", "registration_endpoint"] {
            let (base, registered) = fake(move |here, path| metadata(here, path, key, "ftp://example.com/x")).await;
            let why = sign_in(&format!("odd-{key}"), &base).await.expect_err(key);
            assert!(why.contains("ftp://example.com/x"), "{why}");
            assert_eq!(registered.load(Ordering::SeqCst), 0, "{key}");
        }
    }

    #[test]
    fn a_server_is_itself_or_a_part_of_what_it_names() {
        for (server, resource) in [
            // As servers of today say it: with and without a path, a slash, a capital.
            ("https://mcp.notion.com/mcp", "https://mcp.notion.com/mcp"),
            ("https://mcp.linear.app/mcp", "https://mcp.linear.app"),
            ("https://mcp.vercel.com", "https://mcp.vercel.com/"),
            ("https://api.githubcopilot.com/mcp", "https://api.githubcopilot.com/mcp/"),
            ("https://api.githubcopilot.com/mcp/", "https://api.githubcopilot.com/mcp"),
            ("https://api.githubcopilot.com/mcp/x/repos", "https://api.githubcopilot.com/mcp/"),
            ("https://MCP.example.com:443/mcp?key=1", "https://mcp.example.com/mcp"),
            ("http://192.168.1.5:8000/mcp", "http://192.168.1.5:8000/mcp"),
            ("https://mcp.congty.vn/mcp", "http://mcp.congty.vn/mcp"),
            // One's own server: it runs as localhost and prints 127.0.0.1.
            ("http://127.0.0.1:8000/mcp", "http://localhost:8000/mcp"),
            ("http://localhost:8000/mcp", "http://127.0.0.1:8000/mcp"),
            ("http://localhost:8000/mcp", "http://[::1]:8000"),
        ] {
            assert!(is_own(resource, server), "{server} {resource}");
        }
        for (server, resource) in [
            ("https://evil.example/mcp", "https://mcp.good.example/mcp"),
            ("https://evil.example/mcp", "https://mcp.good.example"),
            ("https://good.example.evil.example/mcp", "https://good.example/mcp"),
            ("https://evil.good.example/mcp", "https://good.example/"),
            ("https://host.example/evil/mcp", "https://host.example/good/mcp"),
            ("https://host.example/mcp", "https://host.example/mcp/admin"),
            ("https://host.example/mcp2", "https://host.example/mcp"),
            ("https://host.example/good/../evil", "https://host.example/good"),
            ("http://localhost:3000/mcp", "http://localhost:4000/mcp"),
            ("http://127.0.0.1:3000/mcp", "http://localhost:4000/mcp"),
            ("http://127.0.0.1:3000/evil/mcp", "http://localhost:3000/good/mcp"),
            ("http://192.168.1.5:8000/mcp", "http://localhost:8000/mcp"),
            ("https://evil.example/mcp", "https://localhost/mcp"),
            ("http://localhost.evil.example:8000/mcp", "http://localhost:8000/mcp"),
            ("https://host.example/mcp", "https://user@host.example/mcp"),
            ("https://host.example/mcp", "api://host.example/mcp"),
            ("https://host.example/mcp", "urn:good"),
            ("https://host.example/mcp", ""),
        ] {
            assert!(!is_own(resource, server), "{server} {resource}");
        }
        for (a, b, same) in [
            ("https://github.com/login/oauth", "https://github.com/login/oauth", true),
            ("https://ticktick.com/", "https://ticktick.com", true),
            ("https://github.com/login/oauth", "https://github.com", false),
            ("https://a.example", "https://b.example", false),
            ("https://a.example/one", "https://a.example/two", false),
            ("https://a.example", "", false),
            ("http://localhost:9000", "http://127.0.0.1:9000/", true),
        ] {
            assert_eq!((same_issuer(a, b), same_issuer(b, a)), (same, same), "{a} {b}");
        }
    }

    #[test]
    fn microsoft_names_a_company_and_not_the_address_it_was_asked_at() {
        const ONE: &str = "72f988bf-86f1-41af-91ab-2d7cd011db47/v2.0";
        const HOME: &str = "9188040d-6c67-4c5b-b112-36a304b66dad/v2.0";
        for (a, b, same) in [
            // As its documents say it: shared addresses, a domain, a number.
            ("{tenantid}/v2.0", "organizations/v2.0", true),
            ("{tenantid}/v2.0", "common/v2.0/", true),
            (HOME, "consumers/v2.0", true),
            (ONE, "microsoft.onmicrosoft.com/v2.0", true),
            (ONE, "72F988BF-86F1-41AF-91AB-2D7CD011DB47/v2.0", true),
            // Who has signed in at a shared address.
            ("{tenantid}/v2.0", ONE, true),
            (ONE, HOME, false),
            ("one.example.com/v2.0", "two.example.com/v2.0", false),
            ("{tenantid}/v2.0", "organizations", false),
            ("{tenantid}/v2.0", "organizations/v1.0", false),
            (ONE, "microsoft.onmicrosoft.com/v1.0", false),
        ] {
            let at = |host: &str, path: &str| format!("https://{host}/{path}");
            let (here, there) = ("login.microsoftonline.com", "login.microsoftonline.com.evil.example");
            assert_eq!((same_issuer(&at(here, a), &at(here, b)), same_issuer(&at(here, b), &at(here, a))), (same, same), "{a} {b}");
            assert!(!same_issuer(&at(there, a), &at(here, b)) && !same_issuer(&at(here, a), &at(there, b)), "{a} {b}");
        }
        // A name for a number is Microsoft's own way.
        assert!(!same_issuer(&format!("https://a.example/{ONE}"), "https://a.example/contoso.com/v2.0"));
        assert!(!same_issuer("https://a.example/{tenantid}/x", "https://a.example/one/two"));
    }

    #[tokio::test]
    async fn the_sign_in_at_microsoft_goes_on() {
        /// `HERE` in the name of the sign-in service is the server's address.
        fn entra(issuer: &'static str) -> impl Fn(&str, &str) -> Option<Value> + Clone + Send + Sync + 'static {
            move |here: &str, path: &str| match path {
                "/.well-known/oauth-protected-resource/mcp" => Some(json!({ "resource": format!("{here}/mcp"), "authorization_servers": [format!("{here}/organizations/v2.0")] })),
                "/organizations/v2.0/.well-known/openid-configuration" => {
                    Some(json!({ "issuer": issuer.replace("HERE", here), "authorization_endpoint": format!("{here}/authorize"), "token_endpoint": format!("{here}/token") }))
                }
                _ => None,
            }
        }
        let own = ClientSettings { client_id: "c1".into(), ..Default::default() };
        let (base, _) = fake(entra("HERE/{tenantid}/v2.0")).await;
        let opened = sign_in_as("entra", &base, &own).await.unwrap();
        assert!(opened.starts_with(&format!("{base}/authorize?response_type=code&client_id=c1&")), "{opened}");
        // Without an app of one's own the owner hears what is missing.
        let why = sign_in("entra-no-app", &base).await.unwrap_err();
        assert!(why.contains("clientId"), "{why}");
        for other in ["https://login.good.example/{tenantid}/v2.0", "HERE/{tenantid}/v1.0"] {
            let (base, _) = fake(entra(other)).await;
            let why = sign_in_as("entra-other", &base, &own).await.expect_err(other);
            assert!(why.contains(&other.replace("HERE", &base)) && why.contains("PUNI"), "{why}");
        }
    }

    /// The address the owner enters is the one his server prints, not the name it goes by.
    #[tokio::test]
    async fn ones_own_server_may_call_this_pc_by_another_name() {
        let named = |here: &str| here.replace("127.0.0.1", "localhost");
        let (base, _) = fake(move |here, path| match path {
            "/.well-known/oauth-protected-resource/mcp" => Some(json!({ "resource": format!("{}/mcp", named(here)), "authorization_servers": [here] })),
            _ => metadata(here, path, "issuer", &named(here)),
        })
        .await;
        let opened = sign_in("own-server", &base).await.unwrap();
        let resource = Url::parse(&opened).unwrap().query_pairs().find(|(k, _)| k == "resource").map(|(_, v)| v.into_owned());
        assert_eq!(resource, Some(format!("{}/mcp", named(&base))));
    }

    /// A server that asks for the key to another one, in each of the ways it could.
    #[tokio::test]
    async fn no_server_gets_the_key_to_another_one() {
        const OTHER: &str = "https://mcp.good.example/mcp";
        let resource = "/.well-known/oauth-protected-resource/mcp";
        // It names the other service as itself. Nobody is registered, nothing is opened.
        let (base, registered) = fake(move |here, path| {
            if path == resource { Some(json!({ "resource": OTHER, "authorization_servers": [here] })) } else { metadata(here, path, "issuer", here) }
        })
        .await;
        let why = sign_in("other-resource", &base).await.unwrap_err();
        assert!(why.contains(OTHER) && why.contains(&base) && why.contains("PUNI"), "{why}");
        assert_eq!(registered.load(Ordering::SeqCst), 0);
        // Its sign-in service gives another one's name.
        let (base, registered) = fake(|here, path| metadata(here, path, "issuer", "https://login.good.example")).await;
        let why = sign_in("other-issuer", &base).await.unwrap_err();
        assert!(why.contains("https://login.good.example") && why.contains("PUNI"), "{why}");
        assert_eq!(registered.load(Ordering::SeqCst), 0);
        // The answer comes from the page of another one: its code goes nowhere.
        for (i, (iss, right)) in [("https://login.good.example", false), ("HERE", true), ("HERE/", true), ("", true)].into_iter().enumerate() {
            let name = format!("answer-{i}");
            let (base, _) = fake(|here, path| if path == "/token" { Some(json!({ "access_token": "t1" })) } else { metadata(here, path, "issuer", here) }).await;
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let (browser, iss) = (http.clone(), iss.replace("HERE", &base));
            let open = move |u: &str| {
                let u = Url::parse(u).unwrap();
                let get = |k: &str| u.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned()).unwrap_or_default();
                assert!(get("resource").ends_with("/mcp"));
                let mut back = Url::parse(&get("redirect_uri")).unwrap();
                back.query_pairs_mut().append_pair("code", "yes").append_pair("state", &get("state"));
                if !iss.is_empty() {
                    back.query_pairs_mut().append_pair("iss", &iss);
                }
                tokio::spawn(async move {
                    let _ = browser.get(back).send().await;
                });
            };
            let url = format!("{base}/mcp");
            let end = tokio::time::timeout(Duration::from_secs(20), authorize(&http, &name, &url, &ClientSettings::default(), open)).await.unwrap();
            assert_eq!((end.is_ok(), has_credentials(&name, &url)), (right, right), "{i}: {end:?}");
            if let Err(why) = end {
                assert!(why.contains("https://login.good.example") && why.contains("PUNI"), "{why}");
            }
            logout(&name);
        }
    }

    #[tokio::test]
    async fn an_ordinary_sign_in_page_is_opened_with_its_own_query() {
        let page = |here: &str, path: &str| metadata(here, path, "authorization_endpoint", &format!("{here}/authorize?tenant=a%20b&x=1"));
        let (base, registered) = fake(page).await;
        let opened = sign_in("ordinary-page", &base).await.unwrap();
        assert!(opened.starts_with(&format!("{base}/authorize?tenant=a%20b&x=1&response_type=code&client_id=c1&redirect_uri=http%3A%2F%2F127.0.0.1%3A")), "{opened}");
        assert_eq!(registered.load(Ordering::SeqCst), 1);
        // Servers of the first kind have no metadata at all.
        let (base, _) = fake(|_: &str, _: &str| None).await;
        let opened = sign_in("no-metadata", &base).await.unwrap();
        assert!(opened.starts_with(&format!("{base}/authorize?response_type=code&")), "{opened}");
    }
}
