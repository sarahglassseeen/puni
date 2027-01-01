//! The Feishu/Lark Open API: tenant access token (cached, refreshed when
//! it expires or is rejected), JSON calls, uploads, resource downloads and
//! the long-connection endpoint.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use punibot_core::channels::SendError;
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Value};

pub const FEISHU_BASE: &str = "https://open.feishu.cn";
pub const LARK_BASE: &str = "https://open.larksuite.com";

/// Codes meaning the tenant token is missing, invalid or expired.
const TOKEN_CODES: &[i64] = &[99991661, 99991663, 99991664, 99991665, 99991668];
/// Rate limits and transient server errors.
const RETRY_CODES: &[i64] = &[99991400, 11232, 11233];
const TIMEOUT: Duration = Duration::from_secs(30);
/// For a file on its way there: 30 MB need more than that on many lines.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub struct Api {
    pub http: reqwest::Client,
    pub base: String,
    app_id: String,
    app_secret: String,
    token: Mutex<Option<(String, Instant)>>,
}

/// `code` and `msg` of a Feishu JSON answer.
fn code_msg(body: &Value) -> (Option<i64>, String) {
    (body.get("code").and_then(Value::as_i64), body.get("msg").and_then(Value::as_str).unwrap_or("").to_string())
}

/// An error for a failed call: 429, 5xx and rate-limit codes are retryable.
fn failure(what: &str, status: u16, code: Option<i64>, msg: &str) -> SendError {
    let retryable = status == 429 || status >= 500 || code.is_some_and(|c| RETRY_CODES.contains(&c));
    let detail = match code {
        Some(c) => format!("Feishu {what}: code {c}: {msg}"),
        None => format!("Feishu {what}: HTTP {status}"),
    };
    SendError { message: detail, retryable, retry_after: (status == 429).then_some(Duration::from_secs(1)) }
}

impl Api {
    pub fn new(http: reqwest::Client, base: &str, app_id: &str, app_secret: &str) -> Self {
        Self { http, base: base.trim_end_matches('/').to_string(), app_id: app_id.into(), app_secret: app_secret.into(), token: Mutex::new(None) }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The tenant access token, fetched again 5 minutes before it expires.
    pub async fn tenant_token(&self) -> Result<String, SendError> {
        if let Some((t, until)) = self.token.lock().unwrap().clone() {
            if Instant::now() < until {
                return Ok(t);
            }
        }
        let resp = self
            .http
            .post(self.url("/open-apis/auth/v3/tenant_access_token/internal"))
            .json(&json!({ "app_id": self.app_id, "app_secret": self.app_secret }))
            .timeout(TIMEOUT)
            .send()
            .await?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let (code, msg) = code_msg(&body);
        let token = body.get("tenant_access_token").and_then(Value::as_str).filter(|t| !t.is_empty());
        match (code, token) {
            (Some(0), Some(t)) => {
                let secs = body.get("expire").and_then(Value::as_u64).unwrap_or(7200);
                let until = Instant::now() + Duration::from_secs(secs.saturating_sub(300).max(60));
                *self.token.lock().unwrap() = Some((t.to_string(), until));
                Ok(t.to_string())
            }
            _ => Err(failure("token", status, code, &msg)),
        }
    }

    fn forget_token(&self) {
        *self.token.lock().unwrap() = None;
    }

    /// Send a request built by `make(token)` (called again once when the
    /// token was rejected) and return the JSON answer with `code == 0`.
    pub async fn send(&self, what: &str, time: Duration, make: impl Fn(&str) -> Result<RequestBuilder, SendError>) -> Result<Value, SendError> {
        for attempt in 0..2 {
            let token = self.tenant_token().await?;
            let resp = make(&token)?.timeout(time).send().await?;
            let status = resp.status().as_u16();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            let (code, msg) = code_msg(&body);
            if code == Some(0) && (200..300).contains(&status) {
                return Ok(body);
            }
            if attempt == 0 && code.is_some_and(|c| TOKEN_CODES.contains(&c)) {
                self.forget_token();
                continue;
            }
            return Err(failure(what, status, code, &msg));
        }
        Err(SendError::retry(format!("Feishu {what}: token rejected")))
    }

    /// A JSON call; `body` is sent as JSON when given.
    pub async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, SendError> {
        let url = self.url(path);
        self.send(path, TIMEOUT, |token| {
            let req = self.http.request(method.clone(), &url).bearer_auth(token);
            Ok(match &body {
                Some(b) => req.json(b),
                None => req,
            })
        })
        .await
    }

    /// Download a message resource; returns the bytes and the file name
    /// from `Content-Disposition`.
    pub async fn download(&self, path: &str, max_bytes: u64) -> Result<(Vec<u8>, Option<String>), SendError> {
        for attempt in 0..2 {
            let token = self.tenant_token().await?;
            let mut resp = self.http.get(self.url(path)).bearer_auth(&token).timeout(Duration::from_secs(120)).send().await?;
            let status = resp.status().as_u16();
            let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
            if ctype.contains("application/json") || !(200..300).contains(&status) {
                let body: Value = resp.json().await.unwrap_or(Value::Null);
                let (code, msg) = code_msg(&body);
                if attempt == 0 && code.is_some_and(|c| TOKEN_CODES.contains(&c)) {
                    self.forget_token();
                    continue;
                }
                return Err(failure("download", status, code, &msg));
            }
            if resp.content_length().is_some_and(|n| n > max_bytes) {
                return Err(SendError::fatal(format!("file is larger than {max_bytes} bytes")));
            }
            let name = resp.headers().get("content-disposition").and_then(|v| v.to_str().ok()).and_then(disposition_name);
            let mut data = Vec::new();
            while let Some(chunk) = resp.chunk().await? {
                data.extend_from_slice(&chunk);
                if data.len() as u64 > max_bytes {
                    return Err(SendError::fatal(format!("file is larger than {max_bytes} bytes")));
                }
            }
            return Ok((data, name));
        }
        Err(SendError::retry("Feishu download: token rejected"))
    }

    /// The long-connection URL and client config (`PingInterval`, …),
    /// asked for with the app id and secret.
    pub async fn ws_endpoint(&self) -> Result<(String, Value), SendError> {
        let resp = self
            .http
            .post(self.url("/callback/ws/endpoint"))
            .header("locale", "zh")
            .json(&json!({ "AppID": self.app_id, "AppSecret": self.app_secret }))
            .timeout(TIMEOUT)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(SendError::retry(format!("Feishu long connection endpoint: HTTP {status}")));
        }
        let body: Value = resp.json().await.map_err(|e| SendError::retry(format!("Feishu long connection endpoint: {e}")))?;
        let (code, msg) = code_msg(&body);
        let url = body.pointer("/data/URL").and_then(Value::as_str).filter(|u| !u.is_empty());
        match (code, url) {
            (Some(0), Some(url)) => Ok((url.to_string(), body.pointer("/data/ClientConfig").cloned().unwrap_or(Value::Null))),
            // System busy, internal error, too many connections: try again later.
            (Some(c), _) if [1, 1000040343, 1000040350].contains(&c) => Err(SendError::retry(format!("Feishu long connection: code {c}: {msg}"))),
            (Some(0), None) => Err(SendError::retry("Feishu long connection: no URL in the answer")),
            _ => Err(SendError::fatal(format!("Feishu refused the long connection (code {}: {msg})", code.unwrap_or(-1)))),
        }
    }
}

/// `filename*=UTF-8''…` or `filename="…"` from a Content-Disposition header.
pub fn disposition_name(header: &str) -> Option<String> {
    let mut plain = None;
    for part in header.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let v = &part[10..];
            let v = v.split_once("''").map(|(_, rest)| rest).unwrap_or(v);
            if let Ok(d) = urlencoding::decode(v.trim_matches('"')) {
                return Some(d.into_owned()).filter(|s| !s.is_empty());
            }
        } else if lower.starts_with("filename=") {
            plain = Some(part[9..].trim_matches('"').to_string()).filter(|s| !s.is_empty());
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_names() {
        assert_eq!(disposition_name("attachment; filename=\"a b.pdf\""), Some("a b.pdf".into()));
        assert_eq!(disposition_name("attachment; filename*=UTF-8''%E6%8A%A5%E5%91%8A.docx"), Some("报告.docx".into()));
        assert_eq!(disposition_name("inline"), None);
    }

    #[test]
    fn failures_are_classified() {
        assert!(failure("x", 500, None, "").retryable);
        assert!(failure("x", 429, None, "").retryable);
        assert!(failure("x", 400, Some(99991400), "rate").retryable);
        assert!(!failure("x", 400, Some(230002), "bot not in chat").retryable);
        assert!(failure("x", 400, Some(230002), "bot not in chat").message.contains("230002"));
    }
}
