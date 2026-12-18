//! Linear OAuth install: PKCE authorize URL, short-lived flows shared
//! between the sign-in and whichever listener receives the callback (the
//! running channel's, or a temporary one opened by the sign-in).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;

use super::client::SCOPES;
use super::Cfg;
use crate::webhook::{Request, Response};

pub const AUTHORIZE_URL: &str = "https://linear.app/oauth/authorize";
pub const FLOW_TTL: Duration = Duration::from_secs(600);

struct Flow {
    deadline: Instant,
    /// `Ok(code)` or `Err(error)` once the callback arrived.
    result: Option<Result<String, String>>,
}

fn flows() -> &'static Mutex<HashMap<String, Flow>> {
    static F: OnceLock<Mutex<HashMap<String, Flow>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

fn random(n: usize) -> String {
    let mut b = vec![0u8; n];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Start a flow: returns (state, PKCE verifier).
pub fn create_flow() -> (String, String) {
    let (state, verifier) = (random(32), random(64));
    let mut f = flows().lock().unwrap();
    let now = Instant::now();
    f.retain(|_, fl| fl.deadline > now);
    f.insert(state.clone(), Flow { deadline: now + FLOW_TTL, result: None });
    (state, verifier)
}

/// The callback arrived. False for unknown, expired or finished flows.
pub fn complete(state: &str, code: Option<String>, error: Option<String>) -> bool {
    let mut f = flows().lock().unwrap();
    match f.get_mut(state) {
        Some(fl) if fl.result.is_none() && fl.deadline > Instant::now() => {
            fl.result = Some(match (code, error) {
                (_, Some(e)) => Err(e),
                (Some(c), None) => Ok(c),
                (None, None) => Err("no code".into()),
            });
            true
        }
        _ => false,
    }
}

pub fn result(state: &str) -> Option<Result<String, String>> {
    flows().lock().unwrap().get(state).and_then(|f| f.result.clone())
}

pub fn remove(state: &str) {
    flows().lock().unwrap().remove(state);
}

pub fn authorization_url(cfg: &Cfg, state: &str, verifier: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref());
    let q: Vec<String> = [
        ("client_id", cfg.client_id.as_str()),
        ("redirect_uri", &cfg.redirect_uri()),
        ("response_type", "code"),
        ("scope", &SCOPES.join(",")),
        ("actor", "app"),
        ("prompt", "consent"),
        ("state", state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
    .collect();
    format!("{}?{}", cfg.authorize_url, q.join("&"))
}

fn page(status: &str) -> String {
    let (title, detail) = match status {
        "received" => ("Authorization received", "Return to punibot while it verifies the Linear workspace. You can close this window."),
        "cancelled" => ("Authorization not completed", "Existing workspace connections are unchanged. Return to punibot to try again."),
        _ => ("Linear connection failed", "This authorization request is invalid or expired. Return to punibot and try again."),
    };
    format!("<!doctype html><html><head><meta charset=utf-8><title>{title}</title></head><body><main><h1>{title}</h1><p>{detail}</p></main></body></html>")
}

/// `GET <oauthCallbackPath>?state=…&code=…|error=…`
pub fn callback(req: &Request) -> Response {
    let nonempty = |k: &str| req.query_param(k).filter(|v| !v.is_empty());
    let (state, code, error) = (nonempty("state"), nonempty("code"), nonempty("error"));
    let Some(state) = state.filter(|_| code.is_some() || error.is_some()) else {
        return Response::html(400, page("invalid"));
    };
    let cancelled = error.is_some();
    if complete(&state, code, error) {
        Response::html(200, page(if cancelled { "cancelled" } else { "received" }))
    } else {
        Response::html(400, page("invalid"))
    }
}
