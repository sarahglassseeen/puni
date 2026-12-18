//! "Sign in with ChatGPT" for open-source apps (OpenAI's token-sharing
//! program, developers.openai.com/siwc): the user's ChatGPT plan pays for
//! requests to the public Responses API. This is OpenAI's supported way for
//! a third-party app to use a ChatGPT subscription.
//!
//! - First sign-in registers the app with `client_id=dynamic_agent_client`
//!   and `agent_name_hint=PUNI`; the callback brings back the issued
//!   `oaiapp_…` client id, kept for every later sign-in, refresh and revocation.
//! - `ext_agent_host_id` is a `urn:uuid` made once per data folder.
//! - The ID token is checked against OpenAI's JWKS (RS256), issuer, audience,
//!   expiry and nonce. Plan use needs the `chatgpt.tokens.use.direct` scope.
//! - Requests: `POST https://api.openai.com/v1/responses` with the access
//!   token, `store: false`, `stream: true`. Models: `GET /v1/models`, entries
//!   with `visibility == "list"`.
//! - Refresh tokens rotate: refreshes run one at a time and the replacement
//!   is stored at once. Sign-out revokes the refresh token.

use base64::Engine;
use serde_json::{json, Value};

use crate::oauth::{accept_callback, jwt_claims, load_token, now_s, pkce, random_b64, reply_page, save_token};
use crate::providers::{ErrorKind, ProviderError};

const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const ISSUER: &str = "https://auth.openai.com";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const RESOURCE: &str = "https://api.openai.com/v1";
pub const API_BASE: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const APP_NAME: &str = "PUNI";
/// Where users see and manage their plan usage.
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
const NAME: &str = "chatgpt";
/// Ports tried for the callback; only the port may change between sign-ins.
const PORTS: [u16; 4] = [1455, 1456, 1457, 1458];

/// The stable host id for this data folder.
fn host_id() -> String {
    if let Some(id) = load_token("chatgpt_host").and_then(|v| v.get("ext_agent_host_id").and_then(Value::as_str).map(str::to_string)) {
        return id;
    }
    let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let _ = save_token("chatgpt_host", &json!({ "ext_agent_host_id": id }));
    id
}

/// The stored sign-in, if any.
pub fn record() -> Option<Value> {
    load_token(NAME)
}

/// Whether the stored grant allows using the ChatGPT plan.
pub fn plan_enabled() -> bool {
    record().and_then(|r| r.get("plan_enabled").and_then(Value::as_bool)).unwrap_or(false)
}

fn issued_client_id() -> Option<String> {
    record().and_then(|r| r.get("client_id").and_then(Value::as_str).map(str::to_string)).filter(|c| c.starts_with("oaiapp_") || (!c.is_empty() && c != DYNAMIC_CLIENT))
}

/// The authorize URL for a first registration (`client_id` = None) or a
/// sign-in with the issued id.
pub fn authorize_url(client_id: Option<&str>, redirect: &str, state: &str, nonce: &str, challenge: &str, id_token_hint: Option<&str>) -> String {
    let enc = |s: &str| urlencoding::encode(s).into_owned();
    let mut q = vec![
        ("response_type", "code".to_string()),
        ("client_id", client_id.unwrap_or(DYNAMIC_CLIENT).to_string()),
        ("redirect_uri", redirect.to_string()),
        ("scope", SCOPE.to_string()),
        ("resource", RESOURCE.to_string()),
        ("state", state.to_string()),
        ("nonce", nonce.to_string()),
        ("code_challenge", challenge.to_string()),
        ("code_challenge_method", "S256".to_string()),
        ("ext_agent_host_id", host_id()),
    ];
    if client_id.is_none() {
        q.push(("agent_name_hint", APP_NAME.to_string()));
    }
    if let Some(h) = id_token_hint.filter(|h| !h.is_empty()) {
        q.push(("id_token_hint", h.to_string()));
    }
    let query: Vec<String> = q.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect();
    format!("{AUTHORIZE}?{}", query.join("&"))
}

// ---------------------------------------------------------------------------
// ID token check (RS256 against the published JWKS)

async fn jwks(http: &reqwest::Client) -> Result<Value, String> {
    static CACHE: std::sync::Mutex<Option<(i64, Value)>> = std::sync::Mutex::new(None);
    if let Some((at, v)) = CACHE.lock().unwrap().clone() {
        if now_s() - at < 3600 {
            return Ok(v);
        }
    }
    let disc: Value = http.get(DISCOVERY).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    let uri = disc.get("jwks_uri").and_then(Value::as_str).ok_or("OpenAI's sign-in metadata has no jwks_uri")?;
    let keys: Value = http.get(uri).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    *CACHE.lock().unwrap() = Some((now_s(), keys.clone()));
    Ok(keys)
}

fn b64(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).map_err(|e| e.to_string())
}

/// Verifies an RS256 JWT with a JWK set and returns its claims.
pub fn verify_jwt(token: &str, keys: &Value) -> Result<Value, String> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("malformed ID token".into());
    };
    let header: Value = serde_json::from_slice(&b64(h)?).map_err(|e| e.to_string())?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err("unexpected ID token algorithm".into());
    }
    let kid = header.get("kid").and_then(Value::as_str).unwrap_or("");
    let key = keys
        .get("keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|k| k.get("kid").and_then(Value::as_str) == Some(kid) || (kid.is_empty() && k.get("kty").and_then(Value::as_str) == Some("RSA")))
        .ok_or("no signing key for the ID token")?;
    let n = b64(key.get("n").and_then(Value::as_str).ok_or("JWK without n")?)?;
    let e = b64(key.get("e").and_then(Value::as_str).ok_or("JWK without e")?)?;
    let message = format!("{h}.{p}");
    ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, message.as_bytes(), &b64(sig)?)
        .map_err(|_| "the ID token signature is not valid".to_string())?;
    serde_json::from_slice(&b64(p)?).map_err(|e| e.to_string())
}

fn check_claims(claims: &Value, client_id: &str, nonce: Option<&str>) -> Result<(), String> {
    if claims.get("iss").and_then(Value::as_str).map(|i| i.trim_end_matches('/')) != Some(ISSUER) {
        return Err("the ID token has the wrong issuer".into());
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(a)) => a == client_id,
        Some(Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(client_id)),
        _ => false,
    };
    if !aud_ok {
        return Err("the ID token is for another app".into());
    }
    if claims.get("exp").and_then(Value::as_i64).is_none_or(|e| e + 300 < now_s()) {
        return Err("the ID token has expired".into());
    }
    if let Some(n) = nonce {
        if claims.get("nonce").and_then(Value::as_str) != Some(n) {
            return Err("the ID token nonce does not match".into());
        }
    }
    Ok(())
}

fn store(v: &Value, client_id: &str, claims: &Value, old: Option<&Value>) -> Result<Value, String> {
    let access = v.get("access_token").and_then(Value::as_str).ok_or("no access token in the reply")?;
    let keep = |k: &str| old.and_then(|o| o.get(k).cloned()).unwrap_or(Value::Null);
    let scope = v.get("scope").and_then(Value::as_str).map(str::to_string).or_else(|| keep("scopes").as_str().map(str::to_string)).unwrap_or_default();
    let expires_in = v.get("expires_in").and_then(Value::as_i64).unwrap_or(3600);
    let rec = json!({
        "access": access,
        "access_token": access,
        "refresh_token": v.get("refresh_token").cloned().filter(|r| !r.is_null()).unwrap_or_else(|| keep("refresh_token")),
        "id_token": v.get("id_token").cloned().filter(|r| !r.is_null()).unwrap_or_else(|| keep("id_token")),
        "token_type": v.get("token_type").cloned().unwrap_or(json!("Bearer")),
        "expires_in": expires_in,
        "expires_at": now_s() + expires_in,
        "earliest_refresh_at": v.get("earliest_refresh_at").cloned().unwrap_or(Value::Null),
        "scopes": scope,
        "plan_enabled": scope.split_whitespace().any(|s| s == PLAN_SCOPE),
        "client_id": client_id,
        "ext_agent_host_id": host_id(),
        "issuer": ISSUER,
        "subject": claims.get("sub").cloned().unwrap_or_else(|| keep("subject")),
        "email": claims.get("email").cloned().unwrap_or_else(|| keep("email")),
        "plan": jwt_claims(access).pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type").cloned().unwrap_or_else(|| keep("plan")),
        "saved_at": now_s(),
    });
    save_token(NAME, &rec)?;
    Ok(rec)
}

/// Signs in with the browser and stores the grant. Returns a short summary
/// for the user (email, and whether the plan can be used).
pub async fn login(http: &reqwest::Client, open_url: impl FnOnce(&str)) -> Result<String, String> {
    let mut listener = None;
    for port in PORTS {
        if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            listener = Some(l);
            break;
        }
    }
    let listener = listener.ok_or("Ports 1455-1458 are busy; close other sign-ins and try again.")?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/auth/callback");
    let previous = record();
    let known_client = issued_client_id();
    let (verifier, challenge) = pkce();
    let (state, nonce) = (random_b64(24), random_b64(24));
    let hint = previous.as_ref().and_then(|r| r.get("id_token").and_then(Value::as_str).map(str::to_string));
    let url = authorize_url(known_client.as_deref(), &redirect, &state, &nonce, &challenge, if known_client.is_some() { hint.as_deref() } else { None });
    open_url(&url);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    let (mut sock, params) = accept_callback(&listener, "/auth/callback", deadline).await?;
    if params.get("state") != Some(&state) {
        reply_page(&mut sock, Some(false)).await;
        return Err("Sign-in state did not match; try again.".into());
    }
    if let Some(e) = params.get("error") {
        reply_page(&mut sock, Some(false)).await;
        return Err(if e == "access_denied" { "The ChatGPT sign-in was declined.".to_string() } else { params.get("error_description").cloned().unwrap_or_else(|| e.clone()) });
    }
    let code = params.get("code").cloned().unwrap_or_default();
    let returned = params.get("client_id").filter(|c| !c.is_empty()).cloned();
    let client_id = match (&known_client, returned) {
        (None, Some(issued)) if issued != DYNAMIC_CLIENT => issued,
        (None, _) => {
            reply_page(&mut sock, Some(false)).await;
            return Err("OpenAI did not issue a client id for PUNI; the registration is incomplete. Try again.".into());
        }
        (Some(known), Some(other)) if *known != other => {
            reply_page(&mut sock, Some(false)).await;
            return Err("The sign-in came back for a different app registration; it was rejected.".into());
        }
        (Some(known), _) => known.clone(),
    };
    let result = async {
        let resp = http
            .post(TOKEN)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id.as_str()),
                ("code", code.as_str()),
                ("code_verifier", verifier.as_str()),
                ("redirect_uri", redirect.as_str()),
                ("resource", RESOURCE),
            ])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(format!("The ChatGPT code exchange failed (HTTP {status}): {}", v.get("error_description").or_else(|| v.get("error")).and_then(Value::as_str).unwrap_or("")));
        }
        let id_token = v.get("id_token").and_then(Value::as_str).ok_or("no ID token in the reply")?;
        let claims = verify_jwt(id_token, &jwks(http).await?)?;
        check_claims(&claims, &client_id, Some(&nonce))?;
        store(&v, &client_id, &claims, previous.as_ref())
    }
    .await;
    reply_page(&mut sock, Some(result.is_ok())).await;
    let rec = result?;
    let email = rec.get("email").and_then(Value::as_str).unwrap_or("your account");
    Ok(if rec.get("plan_enabled").and_then(Value::as_bool) == Some(true) {
        format!("You're using your ChatGPT plan ({email}). Manage usage: {USAGE_URL}")
    } else {
        format!("Signed in as {email}, but plan use was not granted; requests will not be charged to the ChatGPT plan. Sign in again and allow plan use.")
    })
}

static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A valid access token, refreshed when needed (one refresh at a time).
pub async fn access(http: &reqwest::Client, force: bool) -> Result<String, ProviderError> {
    let missing = || ProviderError::new(ErrorKind::NoApiKey, "ChatGPT is not signed in. Use /login chatgpt or Settings → Providers → ChatGPT plan.");
    let fresh = |r: &Value| {
        let exp = r.get("expires_at").and_then(Value::as_i64).unwrap_or(0);
        let a = r.get("access_token").and_then(Value::as_str).unwrap_or("");
        (exp - 120 > now_s() && !a.is_empty()).then(|| a.to_string())
    };
    let rec = record().ok_or_else(missing)?;
    if rec.get("plan_enabled").and_then(Value::as_bool) == Some(false) {
        return Err(ProviderError::new(ErrorKind::Auth, "Plan use was not granted to PUNI. Sign in with ChatGPT again and allow it."));
    }
    if !force {
        if let Some(a) = fresh(&rec) {
            return Ok(a);
        }
    }
    let before = rec.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
    let _g = REFRESH_LOCK.lock().await;
    let rec = record().ok_or_else(missing)?;
    if rec.get("access_token").and_then(Value::as_str).unwrap_or("") != before {
        if let Some(a) = fresh(&rec) {
            return Ok(a);
        }
    }
    let client_id = rec.get("client_id").and_then(Value::as_str).unwrap_or("").to_string();
    let refresh = rec.get("refresh_token").and_then(Value::as_str).unwrap_or("").to_string();
    if client_id.is_empty() || refresh.is_empty() {
        return Err(ProviderError::new(ErrorKind::Auth, "The ChatGPT sign-in expired. Use /login chatgpt again."));
    }
    let resp = http
        .post(TOKEN)
        .header("Accept", "application/json")
        .form(&[("grant_type", "refresh_token"), ("client_id", client_id.as_str()), ("refresh_token", refresh.as_str()), ("resource", RESOURCE)])
        .send()
        .await
        .map_err(|e| ProviderError::new(ErrorKind::Network, e.to_string()))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        if crate::oauth::needs_reauth(&body) {
            // Terminal: the stored grant cannot be used again.
            crate::oauth::logout(NAME);
            return Err(ProviderError::new(ErrorKind::Auth, "The ChatGPT sign-in is no longer valid. Use /login chatgpt again."));
        }
        if body.contains("invalid_client") {
            return Err(ProviderError::new(ErrorKind::Auth, "OpenAI no longer accepts PUNI's app registration (invalid_client). Sign out and sign in with ChatGPT again."));
        }
        return Err(ProviderError::from_status(status, None, &format!("ChatGPT token refresh failed: {body}")));
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| ProviderError::new(ErrorKind::Server, e.to_string()))?;
    // A refreshed ID token is only used for display here; claims are taken unverified.
    let claims = v.get("id_token").and_then(Value::as_str).map(jwt_claims).unwrap_or(Value::Null);
    let rec = store(&v, &client_id, &claims, Some(&rec)).map_err(|e| ProviderError::new(ErrorKind::Auth, e))?;
    Ok(rec.get("access_token").and_then(Value::as_str).unwrap_or("").to_string())
}

/// Revokes the refresh token (best effort) and forgets the sign-in. The app
/// registration (client id and host id) is kept for the next sign-in.
pub async fn logout(http: &reqwest::Client) -> Result<(), String> {
    let Some(rec) = record() else { return Ok(()) };
    let refresh = rec.get("refresh_token").and_then(Value::as_str).unwrap_or("").to_string();
    let client_id = rec.get("client_id").and_then(Value::as_str).unwrap_or("").to_string();
    let mut revoked = refresh.is_empty();
    if !revoked {
        if let Ok(disc) = async { http.get(DISCOVERY).send().await?.json::<Value>().await }.await {
            if let Some(ep) = disc.get("revocation_endpoint").and_then(Value::as_str) {
                for _ in 0..2 {
                    match http.post(ep).form(&[("token", refresh.as_str()), ("token_type_hint", "refresh_token"), ("client_id", client_id.as_str())]).send().await {
                        Ok(r) if r.status().is_success() => {
                            revoked = true;
                            break;
                        }
                        Ok(r) if r.status().is_client_error() => break,
                        _ => continue,
                    }
                }
            }
        }
    }
    // Keep the issued client id so the next sign-in reuses the registration.
    let _ = save_token(NAME, &json!({ "client_id": client_id, "ext_agent_host_id": host_id() }));
    if revoked {
        Ok(())
    } else {
        Err("Signed out here, but the token could not be revoked; disconnect PUNI in ChatGPT → Settings → Connected apps.".into())
    }
}

/// Models the plan allows: `(slug, display name)` in the server's order.
pub async fn list_models(http: &reqwest::Client) -> Result<Vec<(String, String)>, String> {
    let token = access(http, false).await.map_err(|e| e.message)?;
    let v: Value = http.get(format!("{API_BASE}/models")).bearer_auth(token).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    let items = v.get("models").or_else(|| v.get("data")).and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(items
        .iter()
        .filter(|m| m.get("visibility").and_then(Value::as_str).is_none_or(|vis| vis == "list"))
        .filter_map(|m| {
            let slug = m.get("slug").or_else(|| m.get("id")).and_then(Value::as_str)?.to_string();
            let name = m.get("display_name").and_then(Value::as_str).unwrap_or(&slug).to_string();
            Some((slug, name))
        })
        .collect())
}

/// A friendlier text for plan errors from the Responses API.
pub fn explain_error(body: &str) -> Option<String> {
    let pairs = [
        ("subscription_sharing_usage_limit_exceeded", "Your ChatGPT plan's usage limit for PUNI is reached. See and manage usage at https://chatgpt.com/settings/usage"),
        ("subscription_sharing_user_not_eligible", "This ChatGPT account cannot use its plan in other apps."),
        ("subscription_sharing_invalid_user", "ChatGPT did not accept the sign-in. Use /login chatgpt again."),
        ("subscription_sharing_usage_unavailable", "ChatGPT could not check the plan usage right now; try again shortly."),
        ("subscription_sharing_user_unavailable", "ChatGPT plan use is temporarily unavailable; try again shortly."),
        ("subscription_sharing_unsupported_capability", "ChatGPT plan use does not support part of this request (see the error parameter)."),
    ];
    pairs.iter().find(|(code, _)| body.contains(code)).map(|(code, text)| format!("{text} ({code})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_registers_then_reuses_the_client() {
        let first = authorize_url(None, "http://127.0.0.1:1455/auth/callback", "st", "nn", "ch", Some("ignored"));
        assert!(first.starts_with(AUTHORIZE));
        assert!(first.contains("client_id=dynamic_agent_client") && first.contains("agent_name_hint=PUNI"));
        assert!(first.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"));
        assert!(first.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1") && first.contains("chatgpt.tokens.use.direct"));
        assert!(first.contains("ext_agent_host_id=urn%3Auuid%3A"));
        let again = authorize_url(Some("oaiapp_123"), "http://127.0.0.1:1456/auth/callback", "st", "nn", "ch", Some("tok"));
        assert!(again.contains("client_id=oaiapp_123") && !again.contains("agent_name_hint") && again.contains("id_token_hint=tok"));
    }

    #[test]
    fn verifies_rs256_tokens() {
        // A throwaway 2048-bit key, generated for this test only.
        let pkcs8 = include_bytes!("../tests/data/rsa2048.pk8");
        let kp = ring::signature::RsaKeyPair::from_pkcs8(pkcs8).unwrap();
        let comps = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(kp.public());
        let (n, e) = (comps.n.as_slice(), comps.e.as_slice());
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let keys = json!({ "keys": [{ "kty": "RSA", "kid": "k1", "n": enc(n), "e": enc(e) }] });
        let header = enc(br#"{"alg":"RS256","kid":"k1"}"#);
        let claims = json!({ "iss": ISSUER, "aud": "oaiapp_1", "exp": now_s() + 600, "nonce": "nn", "sub": "u1", "email": "a@b.c" });
        let payload = enc(claims.to_string().as_bytes());
        let msg = format!("{header}.{payload}");
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), msg.as_bytes(), &mut sig).unwrap();
        let token = format!("{msg}.{}", enc(&sig));
        let got = verify_jwt(&token, &keys).unwrap();
        assert_eq!(got["sub"], "u1");
        assert!(check_claims(&got, "oaiapp_1", Some("nn")).is_ok());
        assert!(check_claims(&got, "oaiapp_2", Some("nn")).is_err());
        assert!(check_claims(&got, "oaiapp_1", Some("other")).is_err());
        let tampered = format!("{header}.{}.{}", enc(br#"{"sub":"evil"}"#), enc(&sig));
        assert!(verify_jwt(&tampered, &keys).is_err());
        assert!(explain_error(r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}"#).unwrap().contains("settings/usage"));
    }
}
