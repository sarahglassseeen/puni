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

/// Use the refresh token now (after a 401 or near expiry). On a rejected
/// refresh the tokens are dropped so the server shows "sign-in required".
pub async fn refresh_now(http: &reqwest::Client, name: &str, url: &str) -> Result<String, String> {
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
            Err(msg)
        }
    }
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
    for c in candidates {
        if let Some(v) = get_json(http, &c).await {
            if v.get("authorization_servers").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                prm = Some(v);
                break;
            }
        }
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
    for c in auth_server_urls(&issuer_url) {
        let Some(v) = get_json(http, &c).await else { continue };
        let (Some(a), Some(t)) = (v.get("authorization_endpoint").and_then(Value::as_str), v.get("token_endpoint").and_then(Value::as_str)) else {
            continue;
        };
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

/// Wait for the browser to come back with `?code=…&state=…`.
async fn wait_for_code(listener: tokio::net::TcpListener, state: &str) -> Result<String, String> {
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
        register_client(http, endpoint, &redirect_uri, scope.as_deref()).await?
    };

    let (verifier, challenge) = pkce();
    let state = crate::oauth::random_b64(24);
    let mut auth_url = Url::parse(&disc.server.authorization_endpoint).map_err(|e| format!("invalid authorization endpoint: {e}"))?;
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
    let code = wait_for_code(listener, &state).await?;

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
}
